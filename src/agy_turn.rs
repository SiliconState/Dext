//! Dext turn integration for the Antigravity ACP transport.

use crate::*;

impl Agent {
    pub(crate) fn build_agy_prompt_text(&self, sys_env: &str, delivered: Option<usize>) -> String {
        let mut out = String::new();
        let begin = delivered
            .filter(|&index| index <= self.history.len())
            .unwrap_or_else(|| {
                let index = self
                    .history
                    .iter()
                    .rposition(|msg| msg.role == "assistant")
                    .map_or(0, |i| i + 1);
                let prior =
                    render_transcript_for_summary(&self.history[..index], self.context_mode);
                if !prior.trim().is_empty() {
                    out.push_str("[Prior Dext conversation history]\n");
                    out.push_str(self.privacy.redact_text(prior.trim()).text.as_str());
                    out.push_str("\n\n[Current Dext input]\n");
                }
                index
            });
        for msg in &self.history[begin..] {
            for block in &msg.content {
                match block {
                    Block::Text { text } | Block::PartialStream { text } => {
                        if !out.is_empty() && !out.ends_with('\n') {
                            out.push('\n');
                        }
                        out.push_str(text);
                    }
                    Block::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    } => {
                        let tag = if is_error.unwrap_or(false) {
                            "error"
                        } else {
                            "ok"
                        };
                        out.push_str(&format!(
                            "\n[tool_result {tool_use_id} ({tag})]\n{content}\n"
                        ));
                    }
                    _ => {}
                }
            }
        }
        if !sys_env.trim().is_empty() {
            out.push_str("\n\n");
            out.push_str(sys_env.trim());
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn run_agy_acp_turn(
        &mut self,
        sys_stable: &str,
        sys_env: &str,
        effort_override: Option<ThinkingEffort>,
        iterations: &mut u32,
        turn_id: &str,
        objective_apply_fixes_allowed: bool,
        turn_state: &mut orchestrator::TurnRuntimeState,
        denied_signatures: &mut HashSet<String>,
        hooks_approval_decided: &mut bool,
        hooks_approved: &mut bool,
        action_contract_must_mutate: &mut bool,
        action_contract_no_mutation_turns: &mut u32,
    ) -> Result<ParsedProviderStream> {
        const MAX_ACP_TEXT_BYTES: usize = PROVIDER_JSON_BODY_CAP;
        const MAX_ACP_THINKING_BYTES: usize = 4 * 1024 * 1024;

        let binary = agy_acp::resolve_agy_binary().ok_or_else(|| {
            anyhow::anyhow!(
                "agy CLI binary not found on PATH. Install Antigravity CLI (`agy`) or set DEXT_AGY_PATH."
            )
        })?;
        let neutral_tools = self.provider_neutral_tools();
        let mcp_tools: Vec<agy_acp::McpToolSpec> = neutral_tools
            .iter()
            .map(|t| agy_acp::McpToolSpec {
                name: t.name.clone(),
                description: t.description.clone(),
                input_schema: t.schema.clone(),
            })
            .collect();
        let tool_sig = serde_json::to_string(
            &mcp_tools
                .iter()
                .map(|tool| (&tool.name, &tool.description, &tool.input_schema))
                .collect::<Vec<_>>(),
        )?;
        let system_signature = sha256_hex_str(&format!(
            "{}|{}|{}|{}|{}",
            binary.display(),
            sys_stable,
            self.tool_context_profile().as_str(),
            self.wire_tool_profile().as_str(),
            tool_sig,
        ));
        let effort = effort_override.unwrap_or_else(|| self.effective_thinking_effort());
        let startup_timeout = self.first_byte_timeout();

        let needs_restart = self
            .agy_session
            .as_ref()
            .is_none_or(|sess| sess.system_signature() != system_signature);
        if needs_restart {
            self.agy_session = None;
            let system_append =
                agy_acp::build_agy_system_prompt_append(sys_stable, !mcp_tools.is_empty());
            let started = agy_acp::AgySession::start(agy_acp::AgyStartConfig {
                binary,
                model: self.model.clone(),
                effort,
                system_prompt_append: system_append,
                tools: mcp_tools,
                system_signature,
                startup_timeout,
            })
            .await?;
            self.agy_session = Some(started);
        }

        let mut session = self
            .agy_session
            .take()
            .expect("agy session initialized above");
        if let Err(err) = session
            .configure_model_and_effort(&self.model, effort, startup_timeout)
            .await
        {
            self.record_provider_stream_failure(&err.to_string());
            return Err(err);
        }
        let prompt_text = self.build_agy_prompt_text(sys_env, session.delivered_history_len());
        let prompt_id = match session.send_prompt(&prompt_text).await {
            Ok(id) => id,
            Err(err) => {
                self.record_provider_stream_failure(&err.to_string());
                return Err(err);
            }
        };

        let mut mcp_call_rx = session.take_mcp_call_rx();
        let mut text_buf = String::new();
        let mut thinking_buf = String::new();
        let mut step_timeout = self.first_byte_timeout();
        let mut deadline = tokio::time::Instant::now() + step_timeout;
        let mut mcp_call_seq = 0u64;
        let mut tool_rounds = 0u32;
        let mut interrupt_ticker = tokio::time::interval(std::time::Duration::from_millis(25));

        loop {
            tokio::select! {
                _ = async {
                    loop {
                        if self.interrupt.load(Ordering::SeqCst) {
                            break;
                        }
                        interrupt_ticker.tick().await;
                    }
                } => {
                    session.restore_mcp_call_rx(mcp_call_rx);
                    session.cancel_and_drain(prompt_id).await;
                    let _ = self.preserve_interrupted_stream();
                    anyhow::bail!("interrupted by user during agy response");
                }
                msg = queued_runtime_control_waiter(&mut self.runtime_control_rx) => {
                    let runtime_control = apply_runtime_control_for_stream(self, msg);
                    if runtime_control.aborted_stream {
                        session.restore_mcp_call_rx(mcp_call_rx);
                        session.cancel_and_drain(prompt_id).await;
                        return Ok(ParsedProviderStream::stopped("runtime_control"));
                    }
                    continue;
                }
                maybe_call = async {
                    match &mut mcp_call_rx {
                        Some(rx) => rx.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let Some(first_call) = maybe_call else {
                        mcp_call_rx = None;
                        continue;
                    };
                    let mut batch = vec![first_call];
                    if let Some(rx) = &mut mcp_call_rx {
                        for _ in 1..agy_acp::MCP_MAX_CONNECTIONS {
                            let Ok(extra) = rx.try_recv() else { break; };
                            batch.push(extra);
                        }
                    }
                    batch.retain(|call| call.prompt_id == prompt_id && !call.reply_tx.is_closed());
                    if batch.is_empty() {
                        continue;
                    }
                    if tool_rounds >= 128 || tool_rounds > 0 && self.max_iterations.is_some_and(|cap| *iterations >= cap) {
                        session.cancel_and_drain(prompt_id).await;
                        anyhow::bail!("agy ACP tool-round limit reached; continue in a new prompt");
                    }
                    if tool_rounds > 0 {
                        *iterations = iterations.saturating_add(1);
                    }
                    tool_rounds += 1;
                    let mut pending_blocks = Vec::new();
                    if !thinking_buf.is_empty() {
                        let flushed = std::mem::take(&mut thinking_buf);
                        self.emit_stream_updates(vec![streaming::StreamUpdate::ThinkingBlockComplete(
                            flushed.clone(),
                        )]);
                        if !self.quiet_stream_events {
                            self.sink.emit(AgentEvent::ThinkingPreviewCommitted);
                        }
                        pending_blocks.push(Block::Thinking {
                            text: flushed,
                            signature: None,
                        });
                    }
                    if !text_buf.is_empty() {
                        let flushed = std::mem::take(&mut text_buf);
                        self.emit_stream_updates(vec![streaming::StreamUpdate::TextBlockComplete(
                            flushed.clone(),
                        )]);
                        pending_blocks.push(Block::Text { text: flushed });
                    }
                    self.partial_stream_text = None;

                    let mut tool_calls = Vec::with_capacity(batch.len());
                    let mut reply_senders = Vec::with_capacity(batch.len());
                    for call in batch {
                        mcp_call_seq = mcp_call_seq.saturating_add(1);
                        let id = format!("agy-{turn_id}-{iterations}-{mcp_call_seq}");
                        pending_blocks.push(Block::ToolUse {
                            id: id.clone(),
                            name: call.name.clone(),
                            input: call.arguments.clone(),
                        });
                        tool_calls.push((id.clone(), call.name, call.arguments));
                        reply_senders.push((id, call.reply_tx));
                    }
                    turn_state.record_empty_tool_calls(tool_calls.iter().filter(|(_, name, input)| self.tool_call_has_invalid_empty_arguments(name, input)).count());
                    sanitize_recall_tool_inputs_for_history(
                        &mut pending_blocks,
                        &self.privacy,
                        &self.sandbox_root,
                    );
                    if maybe_preserve_assistant_response(
                        &pending_blocks,
                        &mut self.history,
                        self.context_mode,
                    ) {
                        self.checkpoint_latest_session("after_assistant_message");
                    }

                    let round_result = self
                        .execute_tool_round(ToolRoundContext {
                            tool_calls,
                            iterations: *iterations,
                            turn_id: turn_id.to_string(),
                            objective_apply_fixes_allowed,
                            turn_state,
                            denied_signatures: std::mem::take(denied_signatures),
                            hooks_approval_decided: *hooks_approval_decided,
                            hooks_approved: *hooks_approved,
                        })
                        .await;
                    let round = match round_result {
                        Ok(r) => r,
                        Err(err) => {
                            for (_, tx) in reply_senders {
                                let _ = tx.send(agy_acp::McpToolReply {
                                    text: format!("tool execution failed: {err:#}"),
                                    is_error: true,
                                    images: Vec::new(),
                                });
                            }
                            session.cancel_and_drain(prompt_id).await;
                            return Err(err);
                        }
                    };
                    *denied_signatures = round.denied_signatures;
                    *hooks_approval_decided = round.hooks_approval_decided;
                    *hooks_approved = round.hooks_approved;
                    if round.mutation_succeeded {
                        *action_contract_must_mutate = false;
                        *action_contract_no_mutation_turns = 0;
                    }

                    // Pull each tool's recorded result and any live sanitized image
                    // attached by `read_image` from the last user message in history.
                    let mut results = HashMap::<&str, agy_acp::McpToolReply>::new();
                    let current_image_target = self.image_disclosure_target();
                    let mut image_budget = image::ImageBudget::default();
                    if let Some(last_msg) = self.history.last().filter(|msg| msg.role == "user") {
                        for (index, block) in last_msg.content.iter().enumerate() {
                            let Block::ToolResult { tool_use_id, content, is_error, .. } = block else { continue; };
                            let mut reply = agy_acp::McpToolReply {
                                text: content.clone(),
                                is_error: is_error.unwrap_or(false),
                                images: Vec::new(),
                            };
                            // The round emits each image reference immediately after its result.
                            if let Some(block) = last_msg.content.get(index + 1)
                                && let Some((reference, Some(target))) = block_image_reference(block)
                                && target == current_image_target
                            {
                                match active_image_wire_cached(&reference, Some(self.interrupt.as_ref()), &mut image_budget, &self.turn_image_cache) {
                                    Ok(image) => reply.images.push(image),
                                    Err(_) => {
                                        reply.text = "approved image could not be attached".to_string();
                                        reply.is_error = true;
                                    }
                                }
                            }
                            results.insert(tool_use_id, reply);
                        }
                    }
                    for (id, tx) in reply_senders {
                        let _ = tx.send(results.remove(id.as_str()).unwrap_or_else(|| agy_acp::McpToolReply {
                            text: "Dext tool result unavailable".to_string(),
                            is_error: true,
                            images: Vec::new(),
                        }));
                    }
                    if self.interrupt.load(Ordering::SeqCst) {
                        session.cancel_and_drain(prompt_id).await;
                        anyhow::bail!("interrupted by user after agy tool round");
                    }
                    if let Some(halt) = turn_state.empty_tool_call_halt_message() {
                        session.cancel_and_drain(prompt_id).await;
                        anyhow::bail!("{halt}");
                    }
                    if turn_state.should_emit_partial_delivery_hint(round.external_failures) {
                        let hint = orchestrator::partial_delivery_hint();
                        self.sink.emit(AgentEvent::Warn(hint.to_string()));
                        self.history.push(Message { role: "user".to_string(), content: vec![Block::Text { text: format!("[runtime-note] {hint}") }] });
                        turn_state.mark_partial_delivery_hint_emitted();
                        self.checkpoint_latest_session("after_partial_delivery_hint");
                        session.cancel_and_drain(prompt_id).await;
                        return Ok(ParsedProviderStream::stopped("runtime_control"));
                    }
                    if self.inject_queued_steering(turn_state, *iterations, mcp_call_seq as usize, false) {
                        session.cancel_and_drain(prompt_id).await;
                        return Ok(ParsedProviderStream::stopped("runtime_control"));
                    }
                    step_timeout = self.stream_idle_timeout();
                    deadline = tokio::time::Instant::now() + step_timeout;
                }
                ev = tokio::time::timeout_at(deadline, session.next_prompt_event(prompt_id)) => {
                    let event = match ev {
                        Ok(Ok(event)) => event,
                        Ok(Err(err)) => {
                            self.record_provider_stream_failure(&err.to_string());
                            self.preserve_interrupted_stream();
                            return Err(err);
                        }
                        Err(_) => {
                            session.cancel_and_drain(prompt_id).await;
                            let err = anyhow::anyhow!(
                                "agy acp stream timed out after {}s",
                                step_timeout.as_secs()
                            );
                            self.record_provider_stream_failure(&err.to_string());
                            self.preserve_interrupted_stream();
                            return Err(err);
                        }
                    };
                    if matches!(&event, agy_acp::AgyPromptMessage::TextDelta(_) | agy_acp::AgyPromptMessage::ThinkingDelta(_) | agy_acp::AgyPromptMessage::ContextWindow(_)) {
                        step_timeout = self.stream_idle_timeout();
                        deadline = tokio::time::Instant::now() + step_timeout;
                    }
                    match event {
                        agy_acp::AgyPromptMessage::ClientRequest(msg) => {
                            tokio::time::timeout_at(deadline, session.answer_prompt_request(prompt_id, msg))
                                .await.context("agy ACP permission reply timed out")??;
                        }
                        agy_acp::AgyPromptMessage::TextDelta(chunk) => {
                            if !thinking_buf.is_empty() {
                                let flushed = std::mem::take(&mut thinking_buf);
                                self.emit_stream_updates(vec![
                                    streaming::StreamUpdate::ThinkingBlockComplete(flushed),
                                ]);
                                if !self.quiet_stream_events {
                                    self.sink.emit(AgentEvent::ThinkingPreviewCommitted);
                                }
                            }
                            if text_buf.len().saturating_add(chunk.len()) > MAX_ACP_TEXT_BYTES {
                                session.cancel_and_drain(prompt_id).await;
                                anyhow::bail!(
                                    "agy acp response text exceeded {MAX_ACP_TEXT_BYTES}-byte cap"
                                );
                            }
                            text_buf.push_str(&chunk);
                            self.emit_stream_updates(vec![streaming::StreamUpdate::TextDelta(chunk)]);
                        }
                        agy_acp::AgyPromptMessage::ThinkingDelta(chunk) => {
                            if thinking_buf.len().saturating_add(chunk.len()) <= MAX_ACP_THINKING_BYTES {
                                thinking_buf.push_str(&chunk);
                                self.emit_stream_updates(vec![
                                    streaming::StreamUpdate::ThinkingDelta(chunk),
                                ]);
                            }
                        }
                        agy_acp::AgyPromptMessage::ContextWindow(size) => {
                            if size > 0
                                && std::env::var("DEXT_CONTEXT_WINDOW_TOKENS")
                                    .ok()
                                    .is_none_or(|v| v.trim().is_empty())
                                && std::env::var("DEXT_CONTEXT_WINDOW")
                                    .ok()
                                    .is_none_or(|v| v.trim().is_empty())
                            {
                                self.context_window_tokens = size;
                            }
                        }
                        agy_acp::AgyPromptMessage::PromptDone { stop_reason, usage } => {
                            if !matches!(stop_reason.as_deref(), Some("end_turn" | "max_tokens" | "refusal")) {
                                self.preserve_interrupted_stream();
                                anyhow::bail!("agy ACP ended without completing the response: {}", stop_reason.as_deref().unwrap_or("missing stopReason"));
                            }
                            let mut blocks = Vec::new();
                            if !thinking_buf.is_empty() {
                                let flushed = std::mem::take(&mut thinking_buf);
                                self.emit_stream_updates(vec![
                                    streaming::StreamUpdate::ThinkingBlockComplete(flushed.clone()),
                                ]);
                                if !self.quiet_stream_events {
                                    self.sink.emit(AgentEvent::ThinkingPreviewCommitted);
                                }
                                blocks.push(Block::Thinking {
                                    text: flushed,
                                    signature: None,
                                });
                            }
                            if !text_buf.is_empty() {
                                let flushed = std::mem::take(&mut text_buf);
                                self.emit_stream_updates(vec![
                                    streaming::StreamUpdate::TextBlockComplete(flushed.clone()),
                                ]);
                                blocks.push(Block::Text { text: flushed });
                            }
                            match stop_reason.as_deref() {
                                Some("end_turn" | "max_tokens") => {
                                    self.record_provider_success();
                                    session.restore_mcp_call_rx(mcp_call_rx);
                                    self.agy_session = Some(session);
                                }
                                Some("refusal") => {
                                    self.sink.emit(AgentEvent::Warn("[agy ACP] provider refused to continue the response".into()));
                                }
                                _ => unreachable!("checked before committing stream blocks"),
                            }
                            return Ok(ParsedProviderStream {
                                blocks,
                                stop_reason,
                                usage,
                                unfinished_tool_calls: 0,
                            });
                        }
                        agy_acp::AgyPromptMessage::RpcError(detail) => {
                            self.record_provider_stream_failure(&detail);
                            self.preserve_interrupted_stream();
                            anyhow::bail!("agy acp error: {detail}");
                        }
                        agy_acp::AgyPromptMessage::ProcessExited(detail) => {
                            self.record_provider_stream_failure(&detail);
                            self.preserve_interrupted_stream();
                            anyhow::bail!("{detail}");
                        }
                    }
                }
            }
        }
    }
}
