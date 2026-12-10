use crate::provider::RequestContract;
use crate::reasoning_summary::ReasoningSummary;
use crate::{Block, Usage};
use anyhow::{Result, anyhow};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) use crate::sse::{SseDecoder, SseFrame};

const TOOL_ARGUMENT_BUFFER_CAP: usize = 256_000;
const REASONING_BUFFER_CAP: usize = 4 * 1024 * 1024;
const RESPONSE_PART_LIMIT: usize = 1024;
const TEXT_BUFFER_CAP: usize = crate::PROVIDER_JSON_BODY_CAP;
// High-effort Messages signatures can exceed 256 KiB in a single event.
const OPAQUE_REASONING_CAP: usize = crate::PROVIDER_JSON_BODY_CAP;

pub(crate) fn sse_event_cap(contract: RequestContract) -> usize {
    // Responses terminals include full output snapshots and opaque reasoning items;
    // a Messages signature_delta carries the whole opaque thinking signature in one
    // event, which exceeds 256,000 bytes at high reasoning effort.
    match contract {
        RequestContract::AnthropicMessages
        | RequestContract::OpenAiResponses
        | RequestContract::ChatGptResponses
        | RequestContract::AcpStdio => crate::PROVIDER_JSON_BODY_CAP,
        RequestContract::OpenAiChatCompletions => 256_000,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum StreamUpdate {
    TextDelta(String),
    TextBlockComplete(String),
    TextPreviewDiscarded,
    ThinkingDelta(String),
    ThinkingBlockComplete(String),
    ThinkingPreviewDiscarded,
}

#[derive(Debug)]
pub(crate) struct ParsedStream {
    pub(crate) blocks: Vec<Block>,
    pub(crate) stop_reason: Option<String>,
    pub(crate) usage: Usage,
    pub(crate) unknown_events: usize,
    pub(crate) unfinished_tool_calls: usize,
}

pub(crate) struct ProviderStreamParser {
    contract: RequestContract,
    state: ProviderState,
}

enum ProviderState {
    Anthropic(AnthropicState),
    OpenAi(OpenAiState),
    ChatGpt(Box<ChatGptState>),
    AcpUnsupported,
}

#[derive(Default)]
struct AnthropicState {
    blocks: BTreeMap<usize, AnthropicBlock>,
    stop_reason: Option<String>,
    usage: Usage,
    message_started: bool,
    message_stopped: bool,
    unknown_events: usize,
    thinking_bytes: usize,
    text_bytes: usize,
    opaque_bytes: usize,
}

#[derive(Default)]
struct AnthropicBlock {
    kind: String,
    text: String,
    id: String,
    name: String,
    input_json: Option<String>,
    input_json_streamed: bool,
    thinking_signature: Option<String>,
    redacted_data: String,
    stopped: bool,
    implicit_stop: bool,
}

#[derive(Default)]
struct OpenAiState {
    text: String,
    reasoning: String,
    capture_reasoning: bool,
    tool_calls: BTreeMap<usize, ToolCallParts>,
    stop_reason: Option<String>,
    usage: Usage,
    unknown_events: usize,
    preserve_timing_cache: bool,
    done: bool,
}

#[derive(Default)]
struct ChatGptState {
    text: String,
    reasoning: String,
    reasoning_raw_bytes: usize,
    reasoning_summary: ReasoningSummary,
    text_parts: ResponseParts,
    reasoning_parts: ResponseParts,
    reasoning_items: BTreeMap<String, Value>,
    reasoning_item_order: Vec<String>,
    reasoning_item_bytes: usize,
    tool_calls: BTreeMap<String, ToolCallParts>,
    tool_call_order: Vec<String>,
    stop_reason: Option<String>,
    usage: Usage,
    unknown_events: usize,
    completed: bool,
    response_reconciled: bool,
}

#[derive(Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct ResponsePartKey {
    item: Option<String>,
    output: Option<usize>,
    part: Option<usize>,
    summary: bool,
}

impl ResponsePartKey {
    fn read(
        contract: RequestContract,
        event: &str,
        data: &serde_json::Map<String, Value>,
    ) -> Result<Self> {
        let item = optional_string(contract, event, data.get("item_id"), "item_id")?;
        if item
            .as_ref()
            .is_some_and(|id| id.is_empty() || id.len() > 512)
        {
            return Err(protocol_error(contract, event, "invalid text part item_id"));
        }
        let summary = event.starts_with("response.reasoning_summary_text.");
        let position = |key| {
            data.get(key)
                .filter(|value| !value.is_null())
                .map(|value| index(contract, event, value, key))
                .transpose()
        };
        let output = position("output_index")?;
        // An item ID is stable even when a provider omits its redundant output index.
        let output = if item.is_some() { None } else { output };
        Ok(Self {
            item,
            output,
            part: position(if summary {
                "summary_index"
            } else {
                "content_index"
            })?,
            summary,
        })
    }

    fn identified(&self) -> bool {
        self.item.is_some() || self.output.is_some() || self.part.is_some()
    }
}

#[derive(Default)]
struct ResponseParts {
    active: BTreeMap<ResponsePartKey, String>,
    completed: BTreeSet<ResponsePartKey>,
}

impl ResponseParts {
    fn check_limit(
        &self,
        contract: RequestContract,
        event: &str,
        key: &ResponsePartKey,
    ) -> Result<()> {
        if self.active.len() + self.completed.len() >= RESPONSE_PART_LIMIT
            && !self.active.contains_key(key)
        {
            return Err(protocol_error(contract, event, "too many text parts"));
        }
        Ok(())
    }

    fn delta(
        &mut self,
        contract: RequestContract,
        event: &str,
        key: ResponsePartKey,
        delta: &str,
    ) -> Result<()> {
        if self.completed.contains(&key) {
            return Err(protocol_error(
                contract,
                event,
                "delta arrived after text part completion",
            ));
        }
        if delta.is_empty() {
            return Ok(());
        }
        self.check_limit(contract, event, &key)?;
        self.active.entry(key).or_default().push_str(delta);
        Ok(())
    }

    fn finish<'a>(
        &mut self,
        contract: RequestContract,
        event: &str,
        key: ResponsePartKey,
        text: Option<&'a str>,
    ) -> Result<&'a str> {
        if self.completed.contains(&key) {
            return Ok("");
        }
        self.check_limit(contract, event, &key)?;
        let identified = key.identified();
        let fragment = match (self.active.remove(&key), text) {
            (Some(streamed), Some(text)) if identified => {
                text.strip_prefix(&streamed).ok_or_else(|| {
                    protocol_error(
                        contract,
                        event,
                        "final text part conflicts with streamed text",
                    )
                })?
            }
            (Some(_), _) => "",
            (None, Some(text)) => text,
            (None, None) => return Err(protocol_error(contract, event, "missing text")),
        };
        if identified {
            self.completed.insert(key);
        }
        Ok(fragment)
    }
}

impl ChatGptState {
    fn push_reasoning(
        &mut self,
        contract: RequestContract,
        event: &str,
        raw: &str,
        updates: &mut Vec<StreamUpdate>,
    ) -> Result<()> {
        charge_buffer(
            contract,
            event,
            "reasoning summary",
            &mut self.reasoning_raw_bytes,
            raw.len(),
            REASONING_BUFFER_CAP,
        )?;
        let visible = self.reasoning_summary.push(raw);
        if !visible.is_empty() {
            self.reasoning.push_str(&visible);
            updates.push(StreamUpdate::ThinkingDelta(visible));
        }
        Ok(())
    }
}

#[derive(Default)]
struct ToolCallParts {
    id: String,
    name: String,
    arguments: String,
    done: bool,
}

impl ProviderStreamParser {
    pub(crate) fn new(contract: RequestContract, preserve_timing_cache: bool) -> Self {
        let state = match contract {
            RequestContract::AnthropicMessages => {
                ProviderState::Anthropic(AnthropicState::default())
            }
            RequestContract::OpenAiChatCompletions => ProviderState::OpenAi(OpenAiState {
                preserve_timing_cache,
                ..OpenAiState::default()
            }),
            RequestContract::OpenAiResponses | RequestContract::ChatGptResponses => {
                ProviderState::ChatGpt(Box::default())
            }
            RequestContract::AcpStdio => ProviderState::AcpUnsupported,
        };
        Self { contract, state }
    }

    pub(crate) fn capture_openai_reasoning(mut self, enabled: bool) -> Self {
        if let ProviderState::OpenAi(state) = &mut self.state {
            state.capture_reasoning = enabled;
        }
        self
    }

    pub(crate) fn push_frame(&mut self, frame: SseFrame) -> Result<Vec<StreamUpdate>> {
        let contract = self.contract;
        match &mut self.state {
            ProviderState::Anthropic(state) => parse_anthropic_frame(contract, state, frame),
            ProviderState::OpenAi(state) => parse_openai_frame(contract, state, frame),
            ProviderState::ChatGpt(state) => parse_chatgpt_frame(contract, state, frame),
            ProviderState::AcpUnsupported => Err(protocol_error(
                contract,
                "acp",
                "ACP stdio transport does not use SSE framing",
            )),
        }
    }

    pub(crate) fn known_usage(&self) -> Usage {
        match &self.state {
            ProviderState::Anthropic(state) => state.usage,
            ProviderState::OpenAi(state) => state.usage,
            ProviderState::ChatGpt(state) => state.usage,
            ProviderState::AcpUnsupported => Usage::default(),
        }
    }

    pub(crate) fn finish(self) -> Result<ParsedStream> {
        match self.state {
            ProviderState::Anthropic(state) => finish_anthropic(self.contract, state),
            ProviderState::OpenAi(state) => finish_openai(self.contract, state),
            ProviderState::ChatGpt(state) => finish_chatgpt(self.contract, *state),
            ProviderState::AcpUnsupported => Err(protocol_error(
                self.contract,
                "acp",
                "ACP stdio transport does not use SSE framing",
            )),
        }
    }
}

fn parse_json_data(contract: RequestContract, event: &str, data: &str) -> Result<Value> {
    serde_json::from_str(data)
        .map_err(|_| protocol_error(contract, event, "recognized event data is not valid JSON"))
}

fn protocol_error(contract: RequestContract, event: &str, detail: &str) -> anyhow::Error {
    anyhow!(
        "stream protocol error [{}/{}]: {}",
        contract.as_str(),
        bounded_label(event),
        detail
    )
}

fn bounded_label(raw: &str) -> String {
    let mut label = raw
        .chars()
        .take(80)
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>();
    if label.is_empty() {
        label.push_str("unknown");
    }
    label
}

fn bounded_provider_message(raw: &str) -> String {
    const CAP: usize = 512;
    let mut message = raw
        .chars()
        .take(CAP + 1)
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect::<String>();
    if message.chars().count() > CAP {
        message = message.chars().take(CAP).collect();
        message.push('…');
    }
    message
}

fn provider_stream_error(
    contract: RequestContract,
    error: &serde_json::Map<String, Value>,
) -> anyhow::Error {
    let mut detail = serde_json::Map::new();
    for field in ["type", "code", "message"] {
        if let Some(value) = error.get(field).and_then(Value::as_str) {
            let value = if field == "message" {
                bounded_provider_message(value)
            } else {
                bounded_label(value)
            };
            detail.insert(field.to_string(), Value::String(value));
        }
    }
    anyhow!(
        "provider stream error [{}]: {}",
        contract.as_str(),
        Value::Object(detail)
    )
}

fn object<'a>(
    contract: RequestContract,
    event: &str,
    value: &'a Value,
    field: &str,
) -> Result<&'a serde_json::Map<String, Value>> {
    value
        .as_object()
        .ok_or_else(|| protocol_error(contract, event, &format!("{field} must be an object")))
}

fn array<'a>(
    contract: RequestContract,
    event: &str,
    value: &'a Value,
    field: &str,
) -> Result<&'a Vec<Value>> {
    value
        .as_array()
        .ok_or_else(|| protocol_error(contract, event, &format!("{field} must be an array")))
}

fn string<'a>(
    contract: RequestContract,
    event: &str,
    value: &'a Value,
    field: &str,
) -> Result<&'a str> {
    value
        .as_str()
        .ok_or_else(|| protocol_error(contract, event, &format!("{field} must be a string")))
}

fn nonempty_string<'a>(
    contract: RequestContract,
    event: &str,
    value: &'a Value,
    field: &str,
) -> Result<&'a str> {
    let value = string(contract, event, value, field)?;
    if value.trim().is_empty() {
        return Err(protocol_error(
            contract,
            event,
            &format!("{field} must not be empty"),
        ));
    }
    Ok(value)
}

fn index(contract: RequestContract, event: &str, value: &Value, field: &str) -> Result<usize> {
    let raw = value
        .as_u64()
        .ok_or_else(|| protocol_error(contract, event, &format!("{field} must be an integer")))?;
    usize::try_from(raw)
        .map_err(|_| protocol_error(contract, event, &format!("{field} is out of range")))
}

fn optional_string(
    contract: RequestContract,
    event: &str,
    value: Option<&Value>,
    field: &str,
) -> Result<Option<String>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(value) => Ok(Some(string(contract, event, value, field)?.to_string())),
    }
}

fn append_capped(
    contract: RequestContract,
    event: &str,
    field: &str,
    target: &mut String,
    fragment: &str,
) -> Result<()> {
    if target.len().saturating_add(fragment.len()) > TOOL_ARGUMENT_BUFFER_CAP {
        return Err(protocol_error(
            contract,
            event,
            &format!("{field} exceeded {TOOL_ARGUMENT_BUFFER_CAP} bytes"),
        ));
    }
    target.push_str(fragment);
    Ok(())
}

fn charge_buffer(
    contract: RequestContract,
    event: &str,
    field: &str,
    total: &mut usize,
    incoming: usize,
    cap: usize,
) -> Result<()> {
    let next = total.saturating_add(incoming);
    if next > cap {
        return Err(protocol_error(
            contract,
            event,
            &format!("{field} exceeded {cap} bytes"),
        ));
    }
    *total = next;
    Ok(())
}

fn append_reasoning_capped(
    contract: RequestContract,
    event: &str,
    field: &str,
    target: &mut String,
    fragment: &str,
) -> Result<()> {
    if target.len().saturating_add(fragment.len()) > REASONING_BUFFER_CAP {
        return Err(protocol_error(
            contract,
            event,
            &format!("{field} exceeded {REASONING_BUFFER_CAP} bytes"),
        ));
    }
    target.push_str(fragment);
    Ok(())
}

fn tool_arguments_json_is_incomplete(raw: &str) -> bool {
    raw.trim().is_empty() || serde_json::from_str::<Value>(raw).is_err_and(|error| error.is_eof())
}

fn parse_tool_arguments(
    contract: RequestContract,
    event: &str,
    call_label: &str,
    raw: &str,
) -> Result<Value> {
    if raw.len() > TOOL_ARGUMENT_BUFFER_CAP {
        return Err(protocol_error(
            contract,
            event,
            "tool arguments exceeded buffer cap",
        ));
    }
    if raw.trim().is_empty() {
        return Err(protocol_error(
            contract,
            event,
            &format!("tool call {call_label} has empty arguments"),
        ));
    }
    let value: Value = serde_json::from_str(raw).map_err(|_| {
        protocol_error(
            contract,
            event,
            &format!("tool call {call_label} has malformed arguments"),
        )
    })?;
    if !value.is_object() {
        return Err(protocol_error(
            contract,
            event,
            &format!("tool call {call_label} arguments must be a JSON object"),
        ));
    }
    Ok(value)
}

fn parse_anthropic_frame(
    contract: RequestContract,
    state: &mut AnthropicState,
    frame: SseFrame,
) -> Result<Vec<StreamUpdate>> {
    let Some(data_str) = frame.data else {
        return Ok(Vec::new());
    };
    let hint = frame.event.as_deref().unwrap_or("event");
    let data = parse_json_data(contract, hint, &data_str)?;
    let data_object = object(contract, hint, &data, "event data")?;
    let payload_type = data_object
        .get("type")
        .map(|value| string(contract, hint, value, "type"))
        .transpose()?;
    let event = frame.event.as_deref().or(payload_type).unwrap_or_else(|| {
        if data_object.contains_key("error") {
            "error"
        } else {
            "unknown"
        }
    });
    if let (Some(frame_event), Some(payload_type)) = (frame.event.as_deref(), payload_type)
        && frame_event != payload_type
    {
        return Err(protocol_error(
            contract,
            frame_event,
            "event field does not match payload type",
        ));
    }

    match event {
        "message_start" => {
            if state.message_started {
                return Err(protocol_error(contract, event, "duplicate message start"));
            }
            let message = data_object
                .get("message")
                .ok_or_else(|| protocol_error(contract, event, "missing message"))?;
            let message = object(contract, event, message, "message")?;
            if let Some(usage) = message.get("usage") {
                object(contract, event, usage, "message.usage")?;
                state.usage = Usage::parse(usage);
            }
            state.message_started = true;
        }
        "content_block_start" => {
            require_anthropic_message_open(contract, state, event)?;
            let idx = index(
                contract,
                event,
                data_object
                    .get("index")
                    .ok_or_else(|| protocol_error(contract, event, "missing index"))?,
                "index",
            )?;
            if state.blocks.contains_key(&idx) {
                return Err(protocol_error(contract, event, "duplicate block index"));
            }
            let content = data_object
                .get("content_block")
                .ok_or_else(|| protocol_error(contract, event, "missing content_block"))?;
            let content = object(contract, event, content, "content_block")?;
            let kind = nonempty_string(
                contract,
                event,
                content
                    .get("type")
                    .ok_or_else(|| protocol_error(contract, event, "missing content_block.type"))?,
                "content_block.type",
            )?
            .to_string();
            let mut block = AnthropicBlock {
                kind: kind.clone(),
                ..AnthropicBlock::default()
            };
            match kind.as_str() {
                "text" => {
                    let text = string(
                        contract,
                        event,
                        content
                            .get("text")
                            .ok_or_else(|| protocol_error(contract, event, "missing text"))?,
                        "content_block.text",
                    )?;
                    charge_buffer(
                        contract,
                        event,
                        "content_block.text",
                        &mut state.text_bytes,
                        text.len(),
                        TEXT_BUFFER_CAP,
                    )?;
                    block.text.push_str(text);
                }
                "thinking" => {
                    block.text = string(
                        contract,
                        event,
                        content
                            .get("thinking")
                            .ok_or_else(|| protocol_error(contract, event, "missing thinking"))?,
                        "content_block.thinking",
                    )?
                    .to_string();
                    if state.thinking_bytes.saturating_add(block.text.len()) > REASONING_BUFFER_CAP
                    {
                        return Err(protocol_error(
                            contract,
                            event,
                            &format!(
                                "content_block.thinking exceeded {REASONING_BUFFER_CAP} bytes"
                            ),
                        ));
                    }
                    state.thinking_bytes = state.thinking_bytes.saturating_add(block.text.len());
                    block.thinking_signature = optional_string(
                        contract,
                        event,
                        content.get("signature"),
                        "content_block.signature",
                    )?;
                    if let Some(signature) = &block.thinking_signature {
                        charge_buffer(
                            contract,
                            event,
                            "content_block.signature",
                            &mut state.opaque_bytes,
                            signature.len(),
                            OPAQUE_REASONING_CAP,
                        )?;
                    }
                }
                "redacted_thinking" => {
                    let data = string(
                        contract,
                        event,
                        content.get("data").ok_or_else(|| {
                            protocol_error(contract, event, "missing redacted data")
                        })?,
                        "content_block.data",
                    )?;
                    charge_buffer(
                        contract,
                        event,
                        "content_block.data",
                        &mut state.opaque_bytes,
                        data.len(),
                        OPAQUE_REASONING_CAP,
                    )?;
                    block.redacted_data.push_str(data);
                }
                "tool_use" => {
                    block.id = nonempty_string(
                        contract,
                        event,
                        content
                            .get("id")
                            .ok_or_else(|| protocol_error(contract, event, "missing tool id"))?,
                        "content_block.id",
                    )?
                    .to_string();
                    block.name = nonempty_string(
                        contract,
                        event,
                        content
                            .get("name")
                            .ok_or_else(|| protocol_error(contract, event, "missing tool name"))?,
                        "content_block.name",
                    )?
                    .to_string();
                    let input = content
                        .get("input")
                        .ok_or_else(|| protocol_error(contract, event, "missing tool input"))?;
                    object(contract, event, input, "content_block.input")?;
                    let encoded = input.to_string();
                    if encoded.len() > TOOL_ARGUMENT_BUFFER_CAP {
                        return Err(protocol_error(
                            contract,
                            event,
                            "tool arguments exceeded buffer cap",
                        ));
                    }
                    block.input_json = Some(encoded);
                }
                _ => {}
            }
            let initial_update = match block.kind.as_str() {
                "thinking" if !block.text.is_empty() => {
                    Some(StreamUpdate::ThinkingDelta(block.text.clone()))
                }
                "text" if !block.text.is_empty() => {
                    Some(StreamUpdate::TextDelta(block.text.clone()))
                }
                _ => None,
            };
            state.blocks.insert(idx, block);
            if let Some(update) = initial_update {
                return Ok(vec![update]);
            }
        }
        "content_block_delta" => {
            require_anthropic_message_open(contract, state, event)?;
            let idx = index(
                contract,
                event,
                data_object
                    .get("index")
                    .ok_or_else(|| protocol_error(contract, event, "missing index"))?,
                "index",
            )?;
            let block = state.blocks.get_mut(&idx).ok_or_else(|| {
                protocol_error(contract, event, "delta references unknown block index")
            })?;
            if block.stopped {
                return Err(protocol_error(contract, event, "delta follows block stop"));
            }
            let delta = data_object
                .get("delta")
                .ok_or_else(|| protocol_error(contract, event, "missing delta"))?;
            let delta = object(contract, event, delta, "delta")?;
            let kind = nonempty_string(
                contract,
                event,
                delta
                    .get("type")
                    .ok_or_else(|| protocol_error(contract, event, "missing delta.type"))?,
                "delta.type",
            )?;
            let mut updates = Vec::new();
            match kind {
                "text_delta" => {
                    require_block_kind(contract, event, block, "text")?;
                    let text = string(
                        contract,
                        event,
                        delta
                            .get("text")
                            .ok_or_else(|| protocol_error(contract, event, "missing delta.text"))?,
                        "delta.text",
                    )?;
                    charge_buffer(
                        contract,
                        event,
                        "delta.text",
                        &mut state.text_bytes,
                        text.len(),
                        TEXT_BUFFER_CAP,
                    )?;
                    block.text.push_str(text);
                    updates.push(StreamUpdate::TextDelta(text.to_string()));
                }
                "thinking_delta" => {
                    require_block_kind(contract, event, block, "thinking")?;
                    let text = string(
                        contract,
                        event,
                        delta.get("thinking").ok_or_else(|| {
                            protocol_error(contract, event, "missing delta.thinking")
                        })?,
                        "delta.thinking",
                    )?;
                    if state.thinking_bytes.saturating_add(text.len()) > REASONING_BUFFER_CAP {
                        return Err(protocol_error(
                            contract,
                            event,
                            &format!("delta.thinking exceeded {REASONING_BUFFER_CAP} bytes"),
                        ));
                    }
                    block.text.push_str(text);
                    state.thinking_bytes = state.thinking_bytes.saturating_add(text.len());
                    updates.push(StreamUpdate::ThinkingDelta(text.to_string()));
                }
                "signature_delta" => {
                    require_block_kind(contract, event, block, "thinking")?;
                    let fragment = string(
                        contract,
                        event,
                        delta.get("signature").ok_or_else(|| {
                            protocol_error(contract, event, "missing delta.signature")
                        })?,
                        "delta.signature",
                    )?;
                    charge_buffer(
                        contract,
                        event,
                        "delta.signature",
                        &mut state.opaque_bytes,
                        fragment.len(),
                        OPAQUE_REASONING_CAP,
                    )?;
                    block
                        .thinking_signature
                        .get_or_insert_with(String::new)
                        .push_str(fragment);
                }
                "redacted_thinking_delta" | "data_delta" => {
                    require_block_kind(contract, event, block, "redacted_thinking")?;
                    let value = string(
                        contract,
                        event,
                        delta
                            .get("data")
                            .ok_or_else(|| protocol_error(contract, event, "missing delta.data"))?,
                        "delta.data",
                    )?;
                    charge_buffer(
                        contract,
                        event,
                        "delta.data",
                        &mut state.opaque_bytes,
                        value.len(),
                        OPAQUE_REASONING_CAP,
                    )?;
                    block.redacted_data.push_str(value);
                }
                "input_json_delta" => {
                    require_block_kind(contract, event, block, "tool_use")?;
                    let fragment = string(
                        contract,
                        event,
                        delta.get("partial_json").ok_or_else(|| {
                            protocol_error(contract, event, "missing delta.partial_json")
                        })?,
                        "delta.partial_json",
                    )?;
                    let target = block.input_json.get_or_insert_default();
                    if !block.input_json_streamed && target == "{}" {
                        if fragment.trim().is_empty() {
                            return Ok(updates);
                        }
                        target.clear();
                    }
                    append_capped(contract, event, "tool arguments", target, fragment)?;
                    block.input_json_streamed = true;
                }
                _ => state.unknown_events = state.unknown_events.saturating_add(1),
            }
            return Ok(updates);
        }
        "content_block_stop" => {
            require_anthropic_message_open(contract, state, event)?;
            let idx = index(
                contract,
                event,
                data_object
                    .get("index")
                    .ok_or_else(|| protocol_error(contract, event, "missing index"))?,
                "index",
            )?;
            let block = state.blocks.get_mut(&idx).ok_or_else(|| {
                protocol_error(contract, event, "stop references unknown block index")
            })?;
            if block.stopped {
                return Err(protocol_error(contract, event, "duplicate block stop"));
            }
            block.stopped = true;
            return Ok(match block.kind.as_str() {
                "text" => vec![StreamUpdate::TextBlockComplete(block.text.clone())],
                "thinking" => vec![StreamUpdate::ThinkingBlockComplete(block.text.clone())],
                _ => Vec::new(),
            });
        }
        "message_delta" => {
            require_anthropic_message_open(contract, state, event)?;
            let delta = data_object
                .get("delta")
                .ok_or_else(|| protocol_error(contract, event, "missing delta"))?;
            let delta = object(contract, event, delta, "delta")?;
            if let Some(reason) = optional_string(
                contract,
                event,
                delta.get("stop_reason"),
                "delta.stop_reason",
            )? {
                state.stop_reason = Some(reason);
            }
            if let Some(usage) = data_object.get("usage") {
                let usage_obj = object(contract, event, usage, "usage")?;
                let parsed = Usage::parse(usage);
                if parsed.output > 0 {
                    state.usage.output = parsed.output;
                }
                if parsed.input > 0 {
                    state.usage.input = parsed.input;
                }
                if usage_obj.contains_key("cache_creation_input_tokens") || parsed.cache_create > 0
                {
                    state.usage.cache_create = parsed.cache_create;
                }
                if usage_obj.contains_key("cache_read_input_tokens") || parsed.cache_read > 0 {
                    state.usage.cache_read = parsed.cache_read;
                }
                if parsed.cost_usd.is_some() {
                    state.usage.cost_usd = parsed.cost_usd;
                }
            }
        }
        "message_stop" => {
            require_anthropic_message_open(contract, state, event)?;
            // Providers occasionally omit the final content_block_stop before
            // message_stop; close open blocks implicitly instead of failing the turn.
            let mut updates = Vec::new();
            for block in state.blocks.values_mut() {
                if block.stopped {
                    continue;
                }
                block.stopped = true;
                block.implicit_stop = true;
                match block.kind.as_str() {
                    "text" => updates.push(StreamUpdate::TextBlockComplete(block.text.clone())),
                    "thinking" => {
                        updates.push(StreamUpdate::ThinkingBlockComplete(block.text.clone()));
                    }
                    _ => {}
                }
            }
            state.message_stopped = true;
            return Ok(updates);
        }
        "error" => {
            let error = data_object
                .get("error")
                .ok_or_else(|| protocol_error(contract, event, "missing error"))?;
            return Err(provider_stream_error(
                contract,
                object(contract, event, error, "error")?,
            ));
        }
        _ => state.unknown_events = state.unknown_events.saturating_add(1),
    }
    Ok(Vec::new())
}

fn require_anthropic_message_open(
    contract: RequestContract,
    state: &AnthropicState,
    event: &str,
) -> Result<()> {
    if !state.message_started {
        return Err(protocol_error(
            contract,
            event,
            "event precedes message start",
        ));
    }
    if state.message_stopped {
        return Err(protocol_error(
            contract,
            event,
            "event follows message stop",
        ));
    }
    Ok(())
}

fn require_block_kind(
    contract: RequestContract,
    event: &str,
    block: &AnthropicBlock,
    expected: &str,
) -> Result<()> {
    if block.kind != expected {
        return Err(protocol_error(
            contract,
            event,
            &format!("delta type does not match {expected} block"),
        ));
    }
    Ok(())
}

fn finish_anthropic(contract: RequestContract, state: AnthropicState) -> Result<ParsedStream> {
    if !state.message_started || !state.message_stopped {
        return Err(protocol_error(
            contract,
            "finalize",
            "stream ended before message_stop",
        ));
    }
    let output_truncated = state.stop_reason.as_deref() == Some("max_tokens");
    let mut unfinished_tool_calls = 0usize;
    let mut blocks = Vec::new();
    for (idx, block) in state.blocks {
        if !block.stopped {
            return Err(protocol_error(
                contract,
                "finalize",
                &format!("block {idx} did not stop"),
            ));
        }
        match block.kind.as_str() {
            "text" => blocks.push(Block::Text { text: block.text }),
            "thinking" => {
                let signature = block.thinking_signature.filter(|value| !value.is_empty());
                if !block.text.is_empty() || signature.is_some() {
                    blocks.push(Block::Thinking {
                        text: block.text,
                        signature,
                    });
                }
            }
            "redacted_thinking" if !block.redacted_data.is_empty() => {
                blocks.push(Block::RedactedThinking {
                    data: block.redacted_data,
                });
            }
            "tool_use" if block.implicit_stop => {
                unfinished_tool_calls += 1;
            }
            "tool_use" => {
                match parse_tool_arguments(
                    contract,
                    "finalize",
                    &format!("block {idx}"),
                    block.input_json.as_deref().unwrap_or(""),
                ) {
                    Ok(input) => blocks.push(Block::ToolUse {
                        id: block.id,
                        name: block.name,
                        input,
                    }),
                    // An explicitly stopped block can still be cut mid-JSON
                    // when max_tokens ends the message. Implicitly stopped tool
                    // blocks are discarded above regardless of buffer shape:
                    // only an explicit completion marker makes a call executable.
                    Err(_)
                        if output_truncated
                            && tool_arguments_json_is_incomplete(
                                block.input_json.as_deref().unwrap_or(""),
                            ) =>
                    {
                        unfinished_tool_calls += 1;
                    }
                    Err(error) => return Err(error),
                }
            }
            _ => {}
        }
    }
    Ok(ParsedStream {
        blocks,
        stop_reason: state.stop_reason,
        usage: state.usage,
        unknown_events: state.unknown_events,
        unfinished_tool_calls,
    })
}

fn parse_openai_frame(
    contract: RequestContract,
    state: &mut OpenAiState,
    frame: SseFrame,
) -> Result<Vec<StreamUpdate>> {
    let Some(data_str) = frame.data else {
        return Ok(Vec::new());
    };
    if data_str.trim() == "[DONE]" {
        state.done = true;
        return Ok(Vec::new());
    }
    if state.done {
        return Err(protocol_error(
            contract,
            "chunk",
            "payload event arrived after stream completion",
        ));
    }
    let data = parse_json_data(contract, "chunk", &data_str)?;
    let data_object = object(contract, "chunk", &data, "chunk")?;
    if let Some(error) = data_object.get("error") {
        let error = object(contract, "error", error, "error")?;
        return Err(provider_stream_error(contract, error));
    }
    let mut recognized = false;
    let mut updates = Vec::new();
    if let Some(choices) = data_object.get("choices") {
        recognized = true;
        for choice in array(contract, "chunk", choices, "choices")? {
            let choice = object(contract, "chunk", choice, "choice")?;
            if let Some(reason) = optional_string(
                contract,
                "chunk",
                choice.get("finish_reason"),
                "finish_reason",
            )? {
                state.stop_reason = Some(reason);
            }
            let delta = choice
                .get("delta")
                .ok_or_else(|| protocol_error(contract, "chunk", "missing choice.delta"))?;
            let delta = object(contract, "chunk", delta, "choice.delta")?;
            if state.capture_reasoning
                && let Some(reasoning) = delta.get("reasoning_content")
                && !reasoning.is_null()
            {
                let reasoning = string(contract, "chunk", reasoning, "delta.reasoning_content")?;
                if !reasoning.is_empty() {
                    append_reasoning_capped(
                        contract,
                        "chunk",
                        "delta.reasoning_content",
                        &mut state.reasoning,
                        reasoning,
                    )?;
                    updates.push(StreamUpdate::ThinkingDelta(reasoning.to_string()));
                }
            }
            if let Some(content) = delta.get("content")
                && !content.is_null()
            {
                let content = string(contract, "chunk", content, "delta.content")?;
                let mut total = state.text.len();
                charge_buffer(
                    contract,
                    "chunk",
                    "delta.content",
                    &mut total,
                    content.len(),
                    TEXT_BUFFER_CAP,
                )?;
                state.text.push_str(content);
                updates.push(StreamUpdate::TextDelta(content.to_string()));
            }
            if let Some(tool_calls) = delta.get("tool_calls").filter(|v| !v.is_null()) {
                for tool_call in array(contract, "chunk", tool_calls, "delta.tool_calls")? {
                    let tool_call = object(contract, "chunk", tool_call, "tool call")?;
                    let idx = index(
                        contract,
                        "chunk",
                        tool_call.get("index").ok_or_else(|| {
                            protocol_error(contract, "chunk", "missing tool call index")
                        })?,
                        "tool call index",
                    )?;
                    let entry = state.tool_calls.entry(idx).or_default();
                    if let Some(id) =
                        optional_string(contract, "chunk", tool_call.get("id"), "tool call id")?
                            .filter(|id| !id.is_empty())
                    {
                        entry.id = id;
                    }
                    if let Some(function) = tool_call.get("function").filter(|v| !v.is_null()) {
                        let function = object(contract, "chunk", function, "tool call function")?;
                        if let Some(name) =
                            optional_string(contract, "chunk", function.get("name"), "tool name")?
                                .filter(|name| !name.is_empty())
                        {
                            entry.name = name;
                        }
                        if let Some(arguments) = function.get("arguments").filter(|v| !v.is_null())
                        {
                            let arguments = string(contract, "chunk", arguments, "tool arguments")?;
                            append_capped(
                                contract,
                                "chunk",
                                "tool arguments",
                                &mut entry.arguments,
                                arguments,
                            )?;
                        }
                    }
                }
            }
        }
    }
    if let Some(timings) = data_object.get("timings") {
        recognized = true;
        object(contract, "chunk", timings, "timings")?;
        if let Some(usage) = Usage::parse_openai_timings(timings) {
            state.usage = usage;
        }
    }
    if let Some(usage) = data_object.get("usage") {
        recognized = true;
        if !usage.is_null() {
            object(contract, "chunk", usage, "usage")?;
            let parsed = Usage::parse_openai(usage);
            if !(state.preserve_timing_cache
                && state.usage.cache_read > 0
                && parsed.cache_read == 0)
            {
                state.usage = parsed;
            }
        }
    }
    if !recognized {
        state.unknown_events = state.unknown_events.saturating_add(1);
    }
    Ok(updates)
}

fn finish_openai(contract: RequestContract, state: OpenAiState) -> Result<ParsedStream> {
    if !state.done && state.stop_reason.is_none() {
        return Err(protocol_error(
            contract,
            "finalize",
            "unexpected EOF before finish_reason or [DONE]; function calls were not accepted",
        ));
    }
    let mut blocks = Vec::new();
    if !state.reasoning.is_empty() {
        blocks.push(Block::Thinking {
            text: state.reasoning,
            signature: None,
        });
    }
    if !state.text.is_empty() {
        blocks.push(Block::Text { text: state.text });
    }
    let output_truncated = state.stop_reason.as_deref() == Some("length");
    let mut unfinished_tool_calls = 0usize;
    for (idx, call) in state.tool_calls {
        if call.id.trim().is_empty() {
            return Err(protocol_error(
                contract,
                "finalize",
                &format!("tool call {idx} has no id"),
            ));
        }
        if call.name.trim().is_empty() {
            return Err(protocol_error(
                contract,
                "finalize",
                &format!("tool call {idx} has no name"),
            ));
        }
        match parse_tool_arguments(contract, "finalize", &idx.to_string(), &call.arguments) {
            Ok(input) => blocks.push(Block::ToolUse {
                id: call.id,
                name: call.name,
                input,
            }),
            // finish_reason=length cuts a call mid-JSON exactly like Anthropic's
            // max_tokens; the same EOF-only rule keeps malformed non-EOF JSON
            // and complete non-object arguments fatal.
            Err(_) if output_truncated && tool_arguments_json_is_incomplete(&call.arguments) => {
                unfinished_tool_calls += 1;
            }
            Err(error) => return Err(error),
        }
    }
    Ok(ParsedStream {
        blocks,
        stop_reason: state.stop_reason,
        usage: state.usage,
        unknown_events: state.unknown_events,
        unfinished_tool_calls,
    })
}

fn parse_chatgpt_frame(
    contract: RequestContract,
    state: &mut ChatGptState,
    frame: SseFrame,
) -> Result<Vec<StreamUpdate>> {
    let Some(data_str) = frame.data else {
        return Ok(Vec::new());
    };
    if data_str.trim() == "[DONE]" {
        state
            .stop_reason
            .get_or_insert_with(|| "completed".to_string());
        state.completed = true;
        return Ok(Vec::new());
    }
    if state.completed {
        return Err(protocol_error(
            contract,
            "event",
            "payload event arrived after stream completion",
        ));
    }
    let data = parse_json_data(contract, "event", &data_str)?;
    let data_object = object(contract, "event", &data, "event data")?;
    let event = nonempty_string(
        contract,
        "event",
        data_object
            .get("type")
            .ok_or_else(|| protocol_error(contract, "event", "missing type"))?,
        "type",
    )?;
    if let Some(frame_event) = frame.event.as_deref()
        && frame_event != event
    {
        return Err(protocol_error(
            contract,
            frame_event,
            "event field does not match payload type",
        ));
    }
    let mut updates = Vec::new();
    match event {
        "error" | "response.failed" => {
            let code = data
                .pointer("/error/code")
                .and_then(Value::as_str)
                .or_else(|| data.pointer("/response/error/code").and_then(Value::as_str))
                .unwrap_or("provider_error");
            let message = data
                .pointer("/error/message")
                .and_then(Value::as_str)
                .or_else(|| {
                    data.pointer("/response/error/message")
                        .and_then(Value::as_str)
                })
                .or_else(|| data.get("message").and_then(Value::as_str))
                .filter(|message| !message.trim().is_empty());
            let code = bounded_label(code);
            let detail = message
                .map(|message| format!("{code}: {}", bounded_provider_message(message)))
                .unwrap_or(code);
            return Err(anyhow!(
                "provider stream error [{}]: {}",
                contract.as_str(),
                detail
            ));
        }
        "response.output_text.delta"
        | "response.reasoning_summary_text.delta"
        | "response.reasoning_text.delta"
        | "response.output_text.done"
        | "response.reasoning_summary_text.done"
        | "response.reasoning_text.done" => {
            let key = ResponsePartKey::read(contract, event, data_object)?;
            let is_text = event.starts_with("response.output_text.");
            let parts = if is_text {
                &mut state.text_parts
            } else {
                &mut state.reasoning_parts
            };
            let delta = if event.ends_with(".done") {
                let text = data_object
                    .get("text")
                    .map(|value| string(contract, event, value, "text"))
                    .transpose()?;
                parts.finish(contract, event, key, text)?
            } else {
                let delta = string(
                    contract,
                    event,
                    data_object
                        .get("delta")
                        .ok_or_else(|| protocol_error(contract, event, "missing delta"))?,
                    "delta",
                )?;
                // Charge the part's bytes before retaining another copy for reconciliation.
                let mut total = if is_text {
                    state.text.len()
                } else {
                    state.reasoning_raw_bytes
                };
                charge_buffer(
                    contract,
                    event,
                    "text part",
                    &mut total,
                    delta.len(),
                    if is_text {
                        TEXT_BUFFER_CAP
                    } else {
                        REASONING_BUFFER_CAP
                    },
                )?;
                parts.delta(contract, event, key, delta)?;
                delta
            };
            if !delta.is_empty() {
                if is_text {
                    let mut total = state.text.len();
                    charge_buffer(
                        contract,
                        event,
                        "text",
                        &mut total,
                        delta.len(),
                        TEXT_BUFFER_CAP,
                    )?;
                    state.text.push_str(delta);
                    updates.push(StreamUpdate::TextDelta(delta.to_string()));
                } else {
                    state.push_reasoning(contract, event, delta, &mut updates)?;
                }
            }
        }
        "response.output_item.added" => {
            let item = data_object
                .get("item")
                .ok_or_else(|| protocol_error(contract, event, "missing item"))?;
            let item = object(contract, event, item, "item")?;
            let item_type = nonempty_string(
                contract,
                event,
                item.get("type")
                    .ok_or_else(|| protocol_error(contract, event, "missing item.type"))?,
                "item.type",
            )?;
            if item_type == "function_call" {
                let item_id = nonempty_string(
                    contract,
                    event,
                    item.get("id")
                        .ok_or_else(|| protocol_error(contract, event, "missing item.id"))?,
                    "item.id",
                )?
                .to_string();
                if state.tool_calls.contains_key(&item_id) {
                    return Err(protocol_error(contract, event, "duplicate function item"));
                }
                let call = ToolCallParts {
                    id: optional_string(contract, event, item.get("call_id"), "item.call_id")?
                        .unwrap_or_default(),
                    name: optional_string(contract, event, item.get("name"), "item.name")?
                        .unwrap_or_default(),
                    arguments: optional_string(
                        contract,
                        event,
                        item.get("arguments"),
                        "item.arguments",
                    )?
                    .unwrap_or_default(),
                    done: false,
                };
                if call.arguments.len() > TOOL_ARGUMENT_BUFFER_CAP {
                    return Err(protocol_error(
                        contract,
                        event,
                        "tool arguments exceeded buffer cap",
                    ));
                }
                state.tool_call_order.push(item_id.clone());
                state.tool_calls.insert(item_id, call);
            }
        }
        "response.function_call_arguments.delta" => {
            let item_id = chatgpt_item_id(contract, event, data_object)?;
            let call = state.tool_calls.get_mut(item_id).ok_or_else(|| {
                protocol_error(contract, event, "delta references unknown function item")
            })?;
            if call.done {
                return Err(protocol_error(
                    contract,
                    event,
                    "delta follows arguments done",
                ));
            }
            let delta = string(
                contract,
                event,
                data_object
                    .get("delta")
                    .ok_or_else(|| protocol_error(contract, event, "missing delta"))?,
                "delta",
            )?;
            append_capped(
                contract,
                event,
                "tool arguments",
                &mut call.arguments,
                delta,
            )?;
        }
        "response.output_item.done" => {
            let item = data_object
                .get("item")
                .ok_or_else(|| protocol_error(contract, event, "missing item"))?;
            let item = object(contract, event, item, "item")?;
            let item_type = nonempty_string(
                contract,
                event,
                item.get("type")
                    .ok_or_else(|| protocol_error(contract, event, "missing item.type"))?,
                "item.type",
            )?;
            if item_type == "function_call" {
                let item_id = nonempty_string(
                    contract,
                    event,
                    item.get("id")
                        .ok_or_else(|| protocol_error(contract, event, "missing item.id"))?,
                    "item.id",
                )?;
                let id = optional_string(contract, event, item.get("call_id"), "item.call_id")?
                    .unwrap_or_default();
                let name = optional_string(contract, event, item.get("name"), "item.name")?
                    .unwrap_or_default();
                let arguments =
                    optional_string(contract, event, item.get("arguments"), "item.arguments")?;
                let call = state.tool_calls.get_mut(item_id).ok_or_else(|| {
                    protocol_error(
                        contract,
                        event,
                        "final function item was not announced by output_item.added",
                    )
                })?;
                let identity_conflicts = (!id.is_empty() && !call.id.is_empty() && call.id != id)
                    || (!name.is_empty() && !call.name.is_empty() && call.name != name);
                if identity_conflicts {
                    return Err(protocol_error(
                        contract,
                        event,
                        "final function item conflicts with streamed state",
                    ));
                }
                if !id.is_empty() {
                    call.id = id;
                }
                if !name.is_empty() {
                    call.name = name;
                }
                if let Some(arguments) = arguments {
                    let arguments_conflict = if call.done {
                        call.arguments != arguments
                    } else {
                        !arguments.starts_with(&call.arguments)
                    };
                    if arguments_conflict {
                        return Err(protocol_error(
                            contract,
                            event,
                            "final function item conflicts with streamed state",
                        ));
                    }
                    if arguments.len() > TOOL_ARGUMENT_BUFFER_CAP {
                        return Err(protocol_error(
                            contract,
                            event,
                            "tool arguments exceeded buffer cap",
                        ));
                    }
                    call.arguments = arguments.to_string();
                    call.done = true;
                }
            } else if item_type == "reasoning" && contract == RequestContract::OpenAiResponses {
                capture_openai_reasoning_items(contract, event, state, [item])?;
            }
        }
        "response.function_call_arguments.done" => {
            let item_id = chatgpt_item_id(contract, event, data_object)?;
            let call = state.tool_calls.get_mut(item_id).ok_or_else(|| {
                protocol_error(contract, event, "done references unknown function item")
            })?;
            if call.done {
                return Err(protocol_error(contract, event, "duplicate arguments done"));
            }
            let arguments = string(
                contract,
                event,
                data_object
                    .get("arguments")
                    .ok_or_else(|| protocol_error(contract, event, "missing arguments"))?,
                "arguments",
            )?;
            if !call.arguments.is_empty() && !arguments.starts_with(&call.arguments) {
                return Err(protocol_error(
                    contract,
                    event,
                    "final arguments conflict with streamed prefix",
                ));
            }
            call.arguments = arguments.to_string();
            if call.arguments.len() > TOOL_ARGUMENT_BUFFER_CAP {
                return Err(protocol_error(
                    contract,
                    event,
                    "tool arguments exceeded buffer cap",
                ));
            }
            call.done = true;
        }
        "response.completed" | "response.done" | "response.incomplete" => {
            let response = data_object
                .get("response")
                .ok_or_else(|| protocol_error(contract, event, "missing response"))?;
            let response = object(contract, event, response, "response")?;
            let status =
                optional_string(contract, event, response.get("status"), "response.status")?;
            let response_incomplete =
                event == "response.incomplete" || status.as_deref() == Some("incomplete");
            if event == "response.incomplete"
                && status
                    .as_deref()
                    .is_some_and(|status| status != "incomplete")
            {
                return Err(protocol_error(
                    contract,
                    event,
                    "response.incomplete conflicted with response status",
                ));
            }
            if status
                .as_deref()
                .is_some_and(|status| !matches!(status, "completed" | "done" | "incomplete"))
            {
                return Err(protocol_error(
                    contract,
                    event,
                    "response terminal status was not usable; function calls were not accepted",
                ));
            }
            if response_incomplete {
                let incomplete_reason = match response.get("incomplete_details") {
                    None | Some(Value::Null) => None,
                    Some(details) => {
                        let details =
                            object(contract, event, details, "response.incomplete_details")?;
                        optional_string(
                            contract,
                            event,
                            details.get("reason"),
                            "response.incomplete_details.reason",
                        )?
                    }
                };
                state.stop_reason = Some(
                    incomplete_reason
                        .filter(|reason| !reason.trim().is_empty())
                        .map(|reason| {
                            format!("incomplete:{}", bounded_label(&reason.to_ascii_lowercase()))
                        })
                        .unwrap_or_else(|| "incomplete".to_string()),
                );
            } else if let Some(status) = status {
                state.stop_reason = Some(status);
            }
            if let Some(usage) = response.get("usage") {
                object(contract, event, usage, "response.usage")?;
                state.usage = Usage::parse_openai(usage);
            }
            let mut terminal_function_items = BTreeSet::new();
            let mut terminal_reasoning_items = Vec::new();
            let terminal_outputs = response
                .get("output")
                .map(|outputs| array(contract, event, outputs, "response.output"))
                .transpose()?;
            let mut terminal_text = None;
            if !response_incomplete && let Some(outputs) = terminal_outputs {
                for output in outputs {
                    let output = object(contract, event, output, "response output item")?;
                    let output_type = nonempty_string(
                        contract,
                        event,
                        output.get("type").ok_or_else(|| {
                            protocol_error(contract, event, "missing output item type")
                        })?,
                        "output item type",
                    )?;
                    if output_type == "message" {
                        collect_terminal_response_text(
                            contract,
                            event,
                            output,
                            &mut terminal_text,
                        )?;
                        continue;
                    }
                    if output_type == "reasoning" && contract == RequestContract::OpenAiResponses {
                        terminal_reasoning_items.push(output);
                        continue;
                    }
                    if output_type != "function_call" {
                        continue;
                    }
                    let item_id = nonempty_string(
                        contract,
                        event,
                        output.get("id").ok_or_else(|| {
                            protocol_error(contract, event, "missing output item id")
                        })?,
                        "output item id",
                    )?
                    .to_string();
                    if !terminal_function_items.insert(item_id.clone()) {
                        return Err(protocol_error(
                            contract,
                            event,
                            "duplicate final function item",
                        ));
                    }
                    let call = ToolCallParts {
                        id: nonempty_string(
                            contract,
                            event,
                            output.get("call_id").ok_or_else(|| {
                                protocol_error(contract, event, "missing output call_id")
                            })?,
                            "output call_id",
                        )?
                        .to_string(),
                        name: nonempty_string(
                            contract,
                            event,
                            output.get("name").ok_or_else(|| {
                                protocol_error(contract, event, "missing output name")
                            })?,
                            "output name",
                        )?
                        .to_string(),
                        arguments: string(
                            contract,
                            event,
                            output.get("arguments").ok_or_else(|| {
                                protocol_error(contract, event, "missing output arguments")
                            })?,
                            "output arguments",
                        )?
                        .to_string(),
                        done: true,
                    };
                    if call.arguments.len() > TOOL_ARGUMENT_BUFFER_CAP {
                        return Err(protocol_error(
                            contract,
                            event,
                            "tool arguments exceeded buffer cap",
                        ));
                    }
                    let Some(streamed) = state.tool_calls.get(&item_id) else {
                        return Err(protocol_error(
                            contract,
                            event,
                            "final function item was not announced by output_item.added",
                        ));
                    };
                    let identity_conflicts = (!streamed.id.is_empty() && streamed.id != call.id)
                        || (!streamed.name.is_empty() && streamed.name != call.name);
                    let arguments_conflict = if streamed.done {
                        streamed.arguments != call.arguments
                    } else {
                        !call.arguments.starts_with(&streamed.arguments)
                    };
                    if identity_conflicts || arguments_conflict {
                        return Err(protocol_error(
                            contract,
                            event,
                            "final function item conflicts with streamed state",
                        ));
                    }
                    state.tool_calls.insert(item_id, call);
                }
            }
            if response_incomplete {
                let discard_all_response_content =
                    state.stop_reason.as_deref() == Some("incomplete:content_filter");
                let accepted_function_items = state
                    .tool_call_order
                    .iter()
                    .filter(|item_id| {
                        !discard_all_response_content
                            && state.tool_calls.get(*item_id).is_some_and(|call| {
                                call.done
                                    && !call.id.trim().is_empty()
                                    && !call.name.trim().is_empty()
                            })
                    })
                    .cloned()
                    .collect::<BTreeSet<_>>();
                state
                    .tool_call_order
                    .retain(|item_id| accepted_function_items.contains(item_id));
                state
                    .tool_calls
                    .retain(|item_id, _| accepted_function_items.contains(item_id));
                if discard_all_response_content {
                    state.reasoning_items.clear();
                    state.reasoning_item_order.clear();
                    state.reasoning_item_bytes = 0;
                }
                if !state.text_parts.active.is_empty()
                    || (discard_all_response_content && !state.text.is_empty())
                {
                    state.text.clear();
                    state.text_parts.active.clear();
                    updates.push(StreamUpdate::TextPreviewDiscarded);
                }
                let discard_thinking_preview = !state.reasoning_parts.active.is_empty()
                    || (discard_all_response_content && state.reasoning_raw_bytes != 0);
                if discard_thinking_preview {
                    state.reasoning.clear();
                    state.reasoning_raw_bytes = 0;
                    state.reasoning_summary = ReasoningSummary::default();
                    state.reasoning_parts.active.clear();
                    updates.push(StreamUpdate::ThinkingBlockComplete(String::new()));
                    updates.push(StreamUpdate::ThinkingPreviewDiscarded);
                }
            }
            // Completed responses must reconcile every unfinished streamed call
            // against the terminal output array. Incomplete responses instead
            // keep only calls finalized by streamed *.done events above.
            if !response_incomplete
                && state.tool_call_order.iter().any(|item_id| {
                    !terminal_function_items.contains(item_id)
                        && !state.tool_calls.get(item_id).is_some_and(|call| call.done)
                })
            {
                return Err(protocol_error(
                    contract,
                    event,
                    "completed response omitted an unfinished streamed function item",
                ));
            }
            capture_openai_reasoning_items(contract, event, state, terminal_reasoning_items)?;
            if let Some(text) = terminal_text {
                // Only a validated successful terminal can replace interleaved preview text.
                if let Some(tail) = text.strip_prefix(&state.text) {
                    if !tail.is_empty() {
                        updates.push(StreamUpdate::TextDelta(tail.to_string()));
                    }
                } else {
                    updates.push(StreamUpdate::TextPreviewDiscarded);
                    if !text.is_empty() {
                        updates.push(StreamUpdate::TextDelta(text.clone()));
                    }
                }
                state.text = text;
            }
            state.completed = true;
            state.response_reconciled = true;
        }
        _ => state.unknown_events = state.unknown_events.saturating_add(1),
    }
    Ok(updates)
}

fn collect_terminal_response_text(
    contract: RequestContract,
    event: &str,
    output: &serde_json::Map<String, Value>,
    text: &mut Option<String>,
) -> Result<()> {
    if optional_string(contract, event, output.get("role"), "message.role")?
        .is_some_and(|role| role != "assistant")
    {
        return Ok(());
    }
    let Some(content) = output.get("content").filter(|value| !value.is_null()) else {
        return Ok(());
    };
    for part in array(contract, event, content, "message.content")? {
        let part = object(contract, event, part, "message content part")?;
        if part.get("type").and_then(Value::as_str) != Some("output_text") {
            continue;
        }
        let fragment = string(
            contract,
            event,
            part.get("text")
                .ok_or_else(|| protocol_error(contract, event, "missing output_text.text"))?,
            "output_text.text",
        )?;
        let text = text.get_or_insert_with(String::new);
        let mut total = text.len();
        charge_buffer(
            contract,
            event,
            "text",
            &mut total,
            fragment.len(),
            TEXT_BUFFER_CAP,
        )?;
        text.push_str(fragment);
    }
    Ok(())
}

fn capture_openai_reasoning_items<'a>(
    contract: RequestContract,
    event: &str,
    state: &mut ChatGptState,
    items: impl IntoIterator<Item = &'a serde_json::Map<String, Value>>,
) -> Result<()> {
    let mut replacements = Vec::new();
    let mut item_ids = BTreeSet::new();
    let mut retained_bytes = state.reasoning_item_bytes;
    let mut replacement_bytes = 0usize;
    for item in items {
        if item.get("type").and_then(Value::as_str) != Some("reasoning") {
            continue;
        }
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
        else {
            continue;
        };
        if !item_ids.insert(id) {
            return Err(protocol_error(
                contract,
                event,
                "duplicate final reasoning item",
            ));
        }
        if item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_none_or(|value| value.is_empty())
        {
            continue;
        }
        if let Some(previous) = state.reasoning_items.get(id) {
            retained_bytes = retained_bytes.saturating_sub(serde_json::to_vec(previous)?.len());
        }
        replacement_bytes = replacement_bytes.saturating_add(serde_json::to_vec(item)?.len());
        replacements.push((id, item));
    }
    // Budget the whole snapshot: one item may grow while another shrinks.
    let total = retained_bytes.saturating_add(replacement_bytes);
    if total > REASONING_BUFFER_CAP {
        return Err(protocol_error(
            contract,
            event,
            "opaque reasoning items exceeded buffer cap",
        ));
    }
    // Drop superseded copies before retaining replacements, keeping original order.
    for &(id, _) in &replacements {
        if state.reasoning_items.remove(id).is_none() {
            state.reasoning_item_order.push(id.to_string());
        }
    }
    for (id, item) in replacements {
        // Opaque ciphertext can differ between streamed and terminal snapshots.
        state
            .reasoning_items
            .insert(id.to_string(), Value::Object(item.clone()));
    }
    state.reasoning_item_bytes = total;
    Ok(())
}

fn chatgpt_item_id<'a>(
    contract: RequestContract,
    event: &str,
    data: &'a serde_json::Map<String, Value>,
) -> Result<&'a str> {
    let value = data
        .get("item_id")
        .or_else(|| data.get("id"))
        .ok_or_else(|| protocol_error(contract, event, "missing item_id"))?;
    nonempty_string(contract, event, value, "item_id")
}

fn finish_chatgpt(contract: RequestContract, mut state: ChatGptState) -> Result<ParsedStream> {
    if !state.completed {
        return Err(protocol_error(
            contract,
            "finalize",
            "unexpected EOF before response completed; function calls were not accepted",
        ));
    }
    if !state.tool_call_order.is_empty() && !state.response_reconciled {
        return Err(protocol_error(
            contract,
            "finalize",
            "function calls require a completed response terminal event",
        ));
    }
    let mut blocks = Vec::new();
    if contract == RequestContract::OpenAiResponses {
        for id in &state.reasoning_item_order {
            let item = state.reasoning_items.remove(id).ok_or_else(|| {
                protocol_error(contract, "finalize", "reasoning item disappeared")
            })?;
            blocks.push(Block::ResponsesReasoning { item });
        }
    }
    state.reasoning.push_str(&state.reasoning_summary.finish());
    if !state.reasoning.is_empty() {
        blocks.push(Block::Thinking {
            text: state.reasoning,
            signature: None,
        });
    }
    if !state.text.is_empty() {
        blocks.push(Block::Text { text: state.text });
    }
    for (idx, item_id) in state.tool_call_order.iter().enumerate() {
        let call = state
            .tool_calls
            .remove(item_id)
            .ok_or_else(|| protocol_error(contract, "finalize", "function item disappeared"))?;
        if !call.done {
            return Err(protocol_error(
                contract,
                "finalize",
                &format!("function item {idx} did not complete"),
            ));
        }
        if call.id.trim().is_empty() || call.name.trim().is_empty() {
            return Err(protocol_error(
                contract,
                "finalize",
                &format!("function item {idx} has incomplete identity"),
            ));
        }
        let input = parse_tool_arguments(
            contract,
            "finalize",
            &format!("function item {idx}"),
            &call.arguments,
        )?;
        blocks.push(Block::ToolUse {
            id: call.id,
            name: call.name,
            input,
        });
    }
    Ok(ParsedStream {
        blocks,
        stop_reason: state.stop_reason,
        usage: state.usage,
        unknown_events: state.unknown_events,
        unfinished_tool_calls: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_completion_preserves_tool_identity_across_placeholder_deltas() {
        let mut parser = ProviderStreamParser::new(RequestContract::OpenAiChatCompletions, false);
        for data in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"{"}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":null}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":null,"function":{"name":null,"arguments":null}}]}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"","function":{"name":"","arguments":"}"}}]},"finish_reason":"tool_calls"}]}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert!(
            matches!(&parsed.blocks[..], [Block::ToolUse { id, name, input }] if id == "call_1" && name == "read_file" && *input == serde_json::json!({}))
        );
    }

    #[test]
    fn responses_emits_done_only_text_after_a_streamed_part() {
        let mut parser = ProviderStreamParser::new(RequestContract::OpenAiResponses, false);
        for (event, data) in [
            (
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta","delta":"first"}"#,
            ),
            (
                "response.output_text.done",
                r#"{"type":"response.output_text.done","text":"first"}"#,
            ),
            (
                "response.output_text.done",
                r#"{"type":"response.output_text.done","text":" second"}"#,
            ),
            (
                "response.completed",
                r#"{"type":"response.completed","response":{"output":[]}}"#,
            ),
        ] {
            parser
                .push_frame(SseFrame {
                    event: Some(event.to_string()),
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert!(matches!(&parsed.blocks[..], [Block::Text { text }] if text == "first second"));
    }

    #[test]
    fn responses_tracks_interleaved_parts_and_ignores_repeated_completion() {
        let mut parser = ProviderStreamParser::new(RequestContract::OpenAiResponses, false);
        let mut push = |data: Value| {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap()
        };
        assert!(push(serde_json::json!({"type":"response.output_text.delta", "item_id":"a", "content_index":0, "delta":""})).is_empty());
        push(
            serde_json::json!({"type":"response.output_text.delta", "item_id":"a", "output_index":0, "content_index":0, "delta":"A"}),
        );
        let b = serde_json::json!({"type":"response.output_text.done", "item_id":"a", "content_index":1, "text":"B"});
        assert_eq!(push(b.clone()), [StreamUpdate::TextDelta("B".to_string())]);
        assert!(push(b).is_empty());
        assert!(push(serde_json::json!({"type":"response.output_text.done", "item_id":"a", "content_index":0, "text":"A"})).is_empty());
        push(
            serde_json::json!({"type":"response.output_text.delta", "item_id":"b", "content_index":0, "delta":""}),
        );
        assert_eq!(
            push(
                serde_json::json!({"type":"response.output_text.done", "item_id":"b", "content_index":0, "text":"C"})
            ),
            [StreamUpdate::TextDelta("C".to_string())]
        );
        push(serde_json::json!({"type":"response.completed", "response":{"output":[]}}));
        assert!(
            matches!(&parser.finish().unwrap().blocks[..], [Block::Text { text }] if text == "ABC")
        );
    }

    #[test]
    fn responses_successful_terminal_restores_authoritative_text_order() {
        use serde_json::json;

        for contract in [
            RequestContract::OpenAiResponses,
            RequestContract::ChatGptResponses,
        ] {
            for (preview, expected) in [
                (None, vec![StreamUpdate::TextDelta("A1B".into())]),
                (Some("A1"), vec![StreamUpdate::TextDelta("B".into())]),
                (Some("A1B"), vec![]),
                (
                    Some("AB1"),
                    vec![
                        StreamUpdate::TextPreviewDiscarded,
                        StreamUpdate::TextDelta("A1B".into()),
                    ],
                ),
            ] {
                let mut parser = ProviderStreamParser::new(contract, false);
                let mut push = |data: Value| {
                    parser
                        .push_frame(SseFrame {
                            event: None,
                            data: Some(data.to_string()),
                        })
                        .unwrap()
                };
                if let Some(preview) = preview {
                    if preview == "AB1" {
                        for (id, output_index, delta) in
                            [("a", 0, "A"), ("b", 1, "B"), ("a", 0, "1")]
                        {
                            push(
                                json!({"type":"response.output_text.delta", "item_id":id, "output_index":output_index, "content_index":0, "delta":delta}),
                            );
                        }
                    } else {
                        push(json!({"type":"response.output_text.delta", "delta":preview}));
                    }
                }
                let updates = push(json!({"type":"response.completed", "response":{"output":[
                    {"type":"message", "id":"a", "role":"assistant", "content":[{"type":"output_text", "text":"A1"}]},
                    {"type":"message", "id":"echo", "role":"user", "content":[{"type":"output_text", "text":"not assistant text"}]},
                    {"type":"message", "id":"b", "role":"assistant", "content":[{"type":"output_text", "text":"B"}]}
                ]}}));
                assert_eq!(updates, expected, "{contract:?}: {preview:?}");
                assert!(
                    matches!(&parser.finish().unwrap().blocks[..], [Block::Text { text }] if text == "A1B")
                );
            }
        }
    }

    #[test]
    fn responses_incomplete_terminal_does_not_restore_snapshot_text() {
        for reason in ["content_filter", "max_output_tokens"] {
            let mut parser = ProviderStreamParser::new(RequestContract::OpenAiResponses, false);
            let updates = parser.push_frame(SseFrame {
                event: None,
                data: Some(serde_json::json!({"type":"response.incomplete", "response":{
                    "status":"incomplete", "incomplete_details":{"reason":reason}, "output":[
                        {"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":"untrusted terminal text"}]}
                    ]
                }}).to_string()),
            }).unwrap();
            assert!(updates.is_empty());
            assert!(parser.finish().unwrap().blocks.is_empty());
        }
    }

    #[test]
    fn reasoning_accumulation_uses_one_uniform_cap() {
        for contract in [
            RequestContract::AnthropicMessages,
            RequestContract::OpenAiChatCompletions,
            RequestContract::OpenAiResponses,
            RequestContract::ChatGptResponses,
        ] {
            let mut reasoning = "x".repeat(REASONING_BUFFER_CAP);
            let error = append_reasoning_capped(contract, "test", "reasoning", &mut reasoning, "y")
                .expect_err("reasoning over the cap must fail")
                .to_string();
            assert!(error.contains("exceeded 4194304 bytes"), "{error}");
            assert_eq!(reasoning.len(), REASONING_BUFFER_CAP);
        }
    }

    #[test]
    fn provider_parsers_enforce_reasoning_byte_caps_at_event_boundaries() {
        fn frame(data: Value) -> SseFrame {
            SseFrame {
                event: None,
                data: Some(data.to_string()),
            }
        }
        let mut anthropic = ProviderStreamParser::new(RequestContract::AnthropicMessages, false);
        anthropic
            .push_frame(frame(
                serde_json::json!({"type":"message_start","message":{"usage":{}}}),
            ))
            .unwrap();
        anthropic
            .push_frame(frame(serde_json::json!({
                "type":"content_block_start", "index":0,
                "content_block":{"type":"thinking","thinking":"x".repeat(REASONING_BUFFER_CAP - 2)}
            })))
            .unwrap();
        anthropic
            .push_frame(frame(serde_json::json!({
                "type":"content_block_delta", "index":0,
                "delta":{"type":"thinking_delta","thinking":"é"}
            })))
            .unwrap();
        anthropic
            .push_frame(frame(
                serde_json::json!({"type":"content_block_stop","index":0}),
            ))
            .unwrap();
        let error = anthropic
            .push_frame(frame(serde_json::json!({
                "type":"content_block_start", "index":1,
                "content_block":{"type":"thinking","thinking":"y"}
            })))
            .unwrap_err();
        assert!(error.to_string().contains("exceeded 4194304 bytes"));
        let ProviderState::Anthropic(state) = &anthropic.state else {
            unreachable!()
        };
        assert_eq!(state.thinking_bytes, REASONING_BUFFER_CAP);
        assert_eq!(state.blocks.len(), 1);

        for contract in [
            RequestContract::OpenAiResponses,
            RequestContract::ChatGptResponses,
        ] {
            for event in [
                "response.reasoning_summary_text.delta",
                "response.reasoning_summary_text.done",
            ] {
                let mut parser = ProviderStreamParser::new(contract, false);
                let field = if event.ends_with(".done") {
                    "text"
                } else {
                    "delta"
                };
                parser
                    .push_frame(frame(
                        serde_json::json!({"type":event, field:"x".repeat(REASONING_BUFFER_CAP)}),
                    ))
                    .unwrap();
                let error = parser
                    .push_frame(frame(serde_json::json!({
                        "type":"response.reasoning_summary_text.delta", "delta":"é"
                    })))
                    .unwrap_err();
                assert!(error.to_string().contains("exceeded 4194304 bytes"));
                let ProviderState::ChatGpt(state) = &parser.state else {
                    unreachable!()
                };
                assert_eq!(state.reasoning.len(), REASONING_BUFFER_CAP);
            }
        }
    }

    #[test]
    fn incomplete_responses_explicitly_discard_reasoning_preview() {
        let contract = RequestContract::ChatGptResponses;
        let mut parser = ProviderStreamParser::new(contract, false);
        let mut updates = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.reasoning_summary_text.delta","delta":"discard me"}"#
                        .to_string(),
                ),
            })
            .unwrap();
        updates.extend(
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(
                        r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[]}}"#
                            .to_string(),
                    ),
                })
                .unwrap(),
        );

        assert_eq!(
            updates,
            vec![
                StreamUpdate::ThinkingDelta("discard me".to_string()),
                StreamUpdate::ThinkingBlockComplete(String::new()),
                StreamUpdate::ThinkingPreviewDiscarded,
            ]
        );
        assert!(parser.finish().unwrap().blocks.is_empty());
    }

    #[test]
    fn anthropic_nonempty_thinking_start_emits_initial_delta() {
        let contract = RequestContract::AnthropicMessages;
        let mut parser = ProviderStreamParser::new(contract, false);
        parser
            .push_frame(SseFrame {
                event: Some("message_start".to_string()),
                data: Some(r#"{"type":"message_start","message":{"usage":{}}}"#.to_string()),
            })
            .unwrap();
        let updates = parser
            .push_frame(SseFrame {
                event: Some("content_block_start".to_string()),
                data: Some(
                    r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"initial reasoning","signature":""}}"#
                        .to_string(),
                ),
            })
            .unwrap();
        assert_eq!(
            updates,
            vec![StreamUpdate::ThinkingDelta("initial reasoning".to_string())]
        );
    }

    #[test]
    fn anthropic_validates_order_identity_and_object_arguments() {
        let contract = RequestContract::AnthropicMessages;
        let mut parser = ProviderStreamParser::new(contract, false);
        for (event, data) in [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":2}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"read_file","input":{}}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"README.md\"}"}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ] {
            parser
                .push_frame(SseFrame {
                    event: Some(event.to_string()),
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::ToolUse { id, name, input }]
                if id == "call_1" && name == "read_file" && input["path"] == "README.md"
        ));

        let mut parser = ProviderStreamParser::new(contract, false);
        parser
            .push_frame(SseFrame {
                event: Some("message_start".to_string()),
                data: Some(r#"{"type":"message_start","message":{"usage":{}}}"#.to_string()),
            })
            .unwrap();
        let error = parser
            .push_frame(SseFrame {
                event: Some("content_block_delta".to_string()),
                data: Some(
                    r#"{"type":"content_block_delta","index":4,"delta":{"type":"text_delta","text":"no"}}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown block index"), "{error}");

        let mut parser = ProviderStreamParser::new(contract, false);
        for (event, data) in [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"read_file","input":{}}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"[1,2]"}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ] {
            parser
                .push_frame(SseFrame {
                    event: Some(event.to_string()),
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser.finish().unwrap_err().to_string();
        assert!(error.contains("arguments must be a JSON object"), "{error}");
    }

    #[test]
    fn anthropic_empty_input_deltas_preserve_empty_object_arguments() {
        let contract = RequestContract::AnthropicMessages;
        let mut parser = ProviderStreamParser::new(contract, false);
        for (event, data) in [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call_1","name":"todo_read","input":{}}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"   "}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":1}"#,
            ),
            (
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"}}"#,
            ),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ] {
            parser
                .push_frame(SseFrame {
                    event: Some(event.to_string()),
                    data: Some(data.to_string()),
                })
                .unwrap();
        }

        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::ToolUse { id, name, input }]
                if id == "call_1" && name == "todo_read" && input == &serde_json::json!({})
        ));
        assert_eq!(parsed.unfinished_tool_calls, 0);
    }

    #[test]
    fn anthropic_empty_input_deltas_do_not_block_later_argument_json() {
        let contract = RequestContract::AnthropicMessages;
        let mut parser = ProviderStreamParser::new(contract, false);
        for (event, data) in [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"read_file","input":{}}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"  "}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"\"README.md\"}"}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ] {
            parser
                .push_frame(SseFrame {
                    event: Some(event.to_string()),
                    data: Some(data.to_string()),
                })
                .unwrap();
        }

        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::ToolUse { input, .. }] if input == &serde_json::json!({"path": "README.md"})
        ));
    }

    #[test]
    fn anthropic_streamed_empty_object_is_not_a_second_placeholder() {
        for (tail, expected) in [
            ("  ", Some(serde_json::json!({}))),
            ("{\"path\":\"README.md\"}", None),
        ] {
            let mut parser = ProviderStreamParser::new(RequestContract::AnthropicMessages, false);
            for data in [
                serde_json::json!({"type":"message_start","message":{}}),
                serde_json::json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"read_file","input":{}}}),
                serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
                serde_json::json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":tail}}),
                serde_json::json!({"type":"content_block_stop","index":0}),
                serde_json::json!({"type":"message_stop"}),
            ] {
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(data.to_string()),
                    })
                    .unwrap();
            }
            match expected {
                Some(expected) => assert!(matches!(parser.finish().unwrap().blocks.as_slice(),
                    [Block::ToolUse { input, .. }] if *input == expected)),
                None => assert!(
                    parser
                        .finish()
                        .unwrap_err()
                        .to_string()
                        .contains("malformed arguments")
                ),
            }
        }
    }

    #[test]
    fn anthropic_message_stop_closes_open_blocks_implicitly() {
        let contract = RequestContract::AnthropicMessages;
        let mut parser = ProviderStreamParser::new(contract, false);
        for (event, data) in [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":2}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"partial answer"}}"#,
            ),
        ] {
            parser
                .push_frame(SseFrame {
                    event: Some(event.to_string()),
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let updates = parser
            .push_frame(SseFrame {
                event: Some("message_stop".to_string()),
                data: Some(r#"{"type":"message_stop"}"#.to_string()),
            })
            .unwrap();
        assert_eq!(
            updates,
            vec![StreamUpdate::TextBlockComplete(
                "partial answer".to_string()
            )]
        );
        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::Text { text }] if text == "partial answer"
        ));
    }

    #[test]
    fn anthropic_only_classifies_eof_argument_json_as_truncated() {
        assert!(tool_arguments_json_is_incomplete(""));
        assert!(tool_arguments_json_is_incomplete(r#"{"path":"cut"#));
        assert!(!tool_arguments_json_is_incomplete(r#"{"path":]"#));
        assert!(!tool_arguments_json_is_incomplete("[]"));
        assert!(!tool_arguments_json_is_incomplete(r#"{"path":"ok"}"#));
    }

    #[test]
    fn anthropic_unfinished_tool_call_is_dropped_not_fatal() {
        let contract = RequestContract::AnthropicMessages;
        // Case 1: explicit content_block_stop, stop_reason=max_tokens, cut JSON.
        let mut parser = ProviderStreamParser::new(contract, false);
        for (event, data) in [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{"input_tokens":2}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"text","text":"working"}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"call_1","name":"write_file","input":{}}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"big.txt\",\"content\":\"trunc"}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":1}"#,
            ),
            (
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
            ),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ] {
            parser
                .push_frame(SseFrame {
                    event: Some(event.to_string()),
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::Text { text }] if text == "working"
        ));
        assert_eq!(parsed.unfinished_tool_calls, 1);
        assert_eq!(parsed.stop_reason.as_deref(), Some("max_tokens"));

        // Case 2: abrupt message_stop never authorizes a tool block, even if
        // the buffered JSON happens to look complete.
        let mut parser = ProviderStreamParser::new(contract, false);
        for (event, data) in [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"write_file","input":{}}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"big.txt\"}"}}"#,
            ),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ] {
            parser
                .push_frame(SseFrame {
                    event: Some(event.to_string()),
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert!(parsed.blocks.is_empty());
        assert_eq!(parsed.unfinished_tool_calls, 1);
        assert_eq!(parsed.stop_reason, None);

        // Case 3: malformed non-EOF JSON remains fatal even at max_tokens.
        let mut parser = ProviderStreamParser::new(contract, false);
        for (event, data) in [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"write_file","input":{}}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"path\":]"}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            (
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
            ),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ] {
            parser
                .push_frame(SseFrame {
                    event: Some(event.to_string()),
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser.finish().unwrap_err().to_string();
        assert!(error.contains("has malformed arguments"), "{error}");

        // Case 4: a syntactically complete non-object remains a protocol error
        // even when max_tokens coincides with the terminal event; it was not cut off.
        let mut parser = ProviderStreamParser::new(contract, false);
        for (event, data) in [
            (
                "message_start",
                r#"{"type":"message_start","message":{"usage":{}}}"#,
            ),
            (
                "content_block_start",
                r#"{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"call_1","name":"write_file","input":{}}}"#,
            ),
            (
                "content_block_delta",
                r#"{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"[]"}}"#,
            ),
            (
                "content_block_stop",
                r#"{"type":"content_block_stop","index":0}"#,
            ),
            (
                "message_delta",
                r#"{"type":"message_delta","delta":{"stop_reason":"max_tokens"}}"#,
            ),
            ("message_stop", r#"{"type":"message_stop"}"#),
        ] {
            parser
                .push_frame(SseFrame {
                    event: Some(event.to_string()),
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser.finish().unwrap_err().to_string();
        assert!(error.contains("arguments must be a JSON object"), "{error}");
    }

    #[test]
    fn openai_null_usage_chunks_preserve_text_and_final_usage() {
        let contract = RequestContract::OpenAiChatCompletions;
        for usage_only_terminal in [false, true] {
            let mut chunks = vec![
                serde_json::json!({"choices":[{"delta":{"role":"assistant","content":""},"finish_reason":null}],"usage":null}),
                serde_json::json!({"choices":[{"delta":{"content":"Hello é"},"finish_reason":null}],"usage":null}),
            ];
            let usage = serde_json::json!({
                "prompt_tokens":17,"completion_tokens":9,"total_tokens":26,
                "prompt_cache_hit_tokens":6,"prompt_cache_miss_tokens":11
            });
            chunks.push(serde_json::json!({
                "choices":[{"delta":{},"finish_reason":"stop"}],
                "usage":if usage_only_terminal { Value::Null } else { usage.clone() }
            }));
            if usage_only_terminal {
                chunks.push(serde_json::json!({"choices":[],"usage":usage}));
            }
            let mut wire = chunks
                .iter()
                .map(|chunk| format!("data: {chunk}\r\n\r\n"))
                .collect::<String>();
            wire.push_str("data: [DONE]\r\n\r\n");
            for chunk_size in [1, 7, wire.len()] {
                let mut decoder = SseDecoder::new(sse_event_cap(contract));
                let mut parser = ProviderStreamParser::new(contract, false);
                let mut updates = Vec::new();
                for bytes in wire.as_bytes().chunks(chunk_size) {
                    for frame in decoder.push(bytes).unwrap() {
                        updates.extend(parser.push_frame(frame).unwrap());
                    }
                }
                for frame in decoder.finish().unwrap() {
                    updates.extend(parser.push_frame(frame).unwrap());
                }
                assert_eq!(
                    updates,
                    [
                        StreamUpdate::TextDelta(String::new()),
                        StreamUpdate::TextDelta("Hello é".to_string()),
                    ]
                );
                let parsed = parser.finish().unwrap();
                assert!(matches!(
                    parsed.blocks.as_slice(),
                    [Block::Text { text }] if text == "Hello é"
                ));
                assert_eq!(parsed.stop_reason.as_deref(), Some("stop"));
                assert_eq!(parsed.usage.input, 11);
                assert_eq!(parsed.usage.cache_read, 6);
                assert_eq!(parsed.usage.output, 9);
                assert_eq!(parsed.unknown_events, 0);
            }
        }
    }

    #[test]
    fn openai_null_usage_preserves_tool_call_assembly() {
        let mut parser = ProviderStreamParser::new(RequestContract::OpenAiChatCompletions, false);
        for data in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"{\"path\":"}}]},"finish_reason":null}],"usage":null}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"README.md\"}"}}]},"finish_reason":null}],"usage":null}"#,
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":12,"completion_tokens":4}}"#,
            "[DONE]",
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::ToolUse { id, name, input }]
                if id == "call_1" && name == "read_file" && input["path"] == "README.md"
        ));
        assert_eq!(parsed.stop_reason.as_deref(), Some("tool_calls"));
        assert_eq!(parsed.usage.input, 12);
        assert_eq!(parsed.usage.output, 4);
        assert_eq!(parsed.unfinished_tool_calls, 0);
    }

    #[test]
    fn openai_null_usage_does_not_clear_known_usage() {
        for preserve_timing_cache in [false, true] {
            for source in [
                serde_json::json!({"usage":{"prompt_tokens":17,"completion_tokens":9,"prompt_cache_hit_tokens":6}}),
                serde_json::json!({"timings":{"prompt_n":11,"predicted_n":9,"cache_n":6}}),
            ] {
                let mut parser = ProviderStreamParser::new(
                    RequestContract::OpenAiChatCompletions,
                    preserve_timing_cache,
                );
                let null_frame = || SseFrame {
                    event: None,
                    data: Some(r#"{"usage":null}"#.to_string()),
                };
                assert!(parser.push_frame(null_frame()).unwrap().is_empty());
                assert_eq!(parser.known_usage().total_tokens(), 0);
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(source.to_string()),
                    })
                    .unwrap();
                assert!(parser.push_frame(null_frame()).unwrap().is_empty());
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some("[DONE]".into()),
                    })
                    .unwrap();
                let known = parser.known_usage();
                assert_eq!(known.input, 11);
                assert_eq!(known.cache_read, 6);
                assert_eq!(known.output, 9);
                let parsed = parser.finish().unwrap();
                assert_eq!(parsed.usage.total_tokens(), 26);
                assert_eq!(parsed.unknown_events, 0);
            }
        }
    }

    #[test]
    fn openai_rejects_non_object_non_null_usage() {
        for usage in [
            serde_json::json!([]),
            serde_json::json!("invalid-usage"),
            serde_json::json!(42),
            serde_json::json!(true),
        ] {
            let mut parser =
                ProviderStreamParser::new(RequestContract::OpenAiChatCompletions, false);
            let error = parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(serde_json::json!({"choices":[],"usage":usage}).to_string()),
                })
                .unwrap_err()
                .to_string();
            assert!(error.contains("usage must be an object"), "{error}");
            assert!(!error.contains("invalid-usage"), "{error}");
        }
    }

    #[test]
    fn openai_requires_completion_before_accepting_text_or_calls() {
        let contract = RequestContract::OpenAiChatCompletions;
        for payload in [
            serde_json::json!({"content":"partial"}),
            serde_json::json!({"tool_calls":[{"index":0,"id":"call_1","function":{"name":"write_file","arguments":"{}"}}]}),
        ] {
            for terminal in [None, Some("done"), Some("finish_reason")] {
                let mut parser = ProviderStreamParser::new(contract, false);
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(
                            serde_json::json!({"choices":[{"delta":payload,"finish_reason":null}]})
                                .to_string(),
                        ),
                    })
                    .unwrap();
                if let Some(terminal) = terminal {
                    let data = if terminal == "done" {
                        "[DONE]".to_string()
                    } else {
                        serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}]})
                            .to_string()
                    };
                    parser
                        .push_frame(SseFrame {
                            event: None,
                            data: Some(data),
                        })
                        .unwrap();
                    assert_eq!(parser.finish().unwrap().blocks.len(), 1);
                } else {
                    let error = parser.finish().unwrap_err().to_string();
                    assert!(
                        error.contains("unexpected EOF before finish_reason or [DONE]"),
                        "{error}"
                    );
                    assert!(crate::orchestrator::classify_stream_error(&error).retry);
                }
            }
        }
        let mut parser = ProviderStreamParser::new(contract, false);
        parser
            .push_frame(SseFrame {
                event: None,
                data: Some("[DONE]".into()),
            })
            .unwrap();
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"choices":[{"delta":{"content":"late"},"finish_reason":null}]}"#.into(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("payload event arrived after stream completion"),
            "{error}"
        );
    }

    #[test]
    fn responses_discarded_terminal_text_has_explicit_buffer_reset() {
        for contract in [
            RequestContract::OpenAiResponses,
            RequestContract::ChatGptResponses,
        ] {
            let mut parser = ProviderStreamParser::new(contract, false);
            parser.push_frame(SseFrame { event: None, data: Some(serde_json::json!({"type":"response.output_text.delta","delta":"discarded draft"}).to_string()) }).unwrap();
            let updates = parser.push_frame(SseFrame { event: None, data: Some(serde_json::json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[]}}).to_string()) }).unwrap();
            assert_eq!(updates, [StreamUpdate::TextPreviewDiscarded]);
            assert!(parser.finish().unwrap().blocks.is_empty());
        }
    }

    #[test]
    fn openai_rejects_malformed_json_incomplete_identity_and_bad_arguments() {
        let contract = RequestContract::OpenAiChatCompletions;
        let mut parser = ProviderStreamParser::new(contract, false);
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some("{not-json".to_string()),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("not valid JSON"), "{error}");
        assert!(!error.contains("not-json"), "{error}");

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"read_file","arguments":"{\"path\":"}}]},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"README.md\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser.finish().unwrap_err().to_string();
        assert!(error.contains("has no id"), "{error}");

        let mut parser = ProviderStreamParser::new(contract, false);
        parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"[]"}}]},"finish_reason":"tool_calls"}]}"#
                        .to_string(),
                ),
            })
            .unwrap();
        let error = parser.finish().unwrap_err().to_string();
        assert!(error.contains("arguments must be a JSON object"), "{error}");
    }

    #[test]
    fn openai_length_truncated_tool_call_is_dropped_not_fatal() {
        let contract = RequestContract::OpenAiChatCompletions;
        let push_all = |parser: &mut ProviderStreamParser, chunks: &[&str]| {
            for data in chunks {
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(data.to_string()),
                    })
                    .unwrap();
            }
        };
        let cut_call = r#"{"choices":[{"delta":{"content":"working","tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"big.txt\",\"content\":\"trunc"}}]},"finish_reason":null}]}"#;

        // Case 1: finish_reason=length with EOF-cut JSON drops the call, keeps
        // the text, and reports the drop instead of failing the turn.
        let mut parser = ProviderStreamParser::new(contract, false);
        push_all(
            &mut parser,
            &[
                cut_call,
                r#"{"choices":[{"delta":{},"finish_reason":"length"}]}"#,
                "[DONE]",
            ],
        );
        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::Text { text }] if text == "working"
        ));
        assert_eq!(parsed.unfinished_tool_calls, 1);
        assert_eq!(parsed.stop_reason.as_deref(), Some("length"));

        // Case 2: the same cut JSON under any other finish_reason stays fatal.
        let mut parser = ProviderStreamParser::new(contract, false);
        push_all(
            &mut parser,
            &[
                cut_call,
                r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
            ],
        );
        let error = parser.finish().unwrap_err().to_string();
        assert!(error.contains("has malformed arguments"), "{error}");

        // Case 3: malformed non-EOF JSON remains fatal even at length.
        let mut parser = ProviderStreamParser::new(contract, false);
        push_all(
            &mut parser,
            &[
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"write_file","arguments":"{\"path\":]"}}]},"finish_reason":"length"}]}"#,
            ],
        );
        let error = parser.finish().unwrap_err().to_string();
        assert!(error.contains("has malformed arguments"), "{error}");

        // Case 4: a complete non-object was not cut off; it stays a protocol error.
        let mut parser = ProviderStreamParser::new(contract, false);
        push_all(
            &mut parser,
            &[
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"write_file","arguments":"[]"}}]},"finish_reason":"length"}]}"#,
            ],
        );
        let error = parser.finish().unwrap_err().to_string();
        assert!(error.contains("arguments must be a JSON object"), "{error}");

        // Case 5: length after a complete call still executes that call; only
        // the call that was actually cut is dropped.
        let mut parser = ProviderStreamParser::new(contract, false);
        push_all(
            &mut parser,
            &[
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"{\"path\":\"README.md\"}"}}]},"finish_reason":null}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":1,"id":"call_2","function":{"name":"write_file","arguments":"{\"path\":\"big"}}]},"finish_reason":"length"}]}"#,
                "[DONE]",
            ],
        );
        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::ToolUse { id, name, input }]
                if id == "call_1" && name == "read_file" && input["path"] == "README.md"
        ));
        assert_eq!(parsed.unfinished_tool_calls, 1);
    }

    #[test]
    fn openai_local_reasoning_streams_and_preserves_thinking_before_output() {
        let contract = RequestContract::OpenAiChatCompletions;
        let mut parser = ProviderStreamParser::new(contract, false).capture_openai_reasoning(true);
        let mut updates = Vec::new();
        for data in [
            r#"{"choices":[{"delta":{"reasoning_content":"plan "},"finish_reason":null}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":"then act","content":"answer","tool_calls":[{"index":0,"id":"call_1","function":{"name":"read_file","arguments":"{\"path\":\"README.md\"}"}}]},"finish_reason":"tool_calls"}]}"#,
            r#"{"choices":[{"delta":{"reasoning_content":null},"finish_reason":null}]}"#,
        ] {
            updates.extend(
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(data.to_string()),
                    })
                    .unwrap(),
            );
        }
        assert_eq!(
            updates,
            [
                StreamUpdate::ThinkingDelta("plan ".to_string()),
                StreamUpdate::ThinkingDelta("then act".to_string()),
                StreamUpdate::TextDelta("answer".to_string()),
            ]
        );

        let parsed = parser.finish().unwrap();
        assert_eq!(parsed.stop_reason.as_deref(), Some("tool_calls"));
        assert!(matches!(
            parsed.blocks.as_slice(),
            [
                Block::Thinking { text, signature: None },
                Block::Text { text: answer },
                Block::ToolUse { id, name, input },
            ] if text == "plan then act"
                && answer == "answer"
                && id == "call_1"
                && name == "read_file"
                && input == &serde_json::json!({"path": "README.md"})
        ));
    }

    #[test]
    fn openai_reasoning_content_is_opt_in_and_strict_when_enabled() {
        let contract = RequestContract::OpenAiChatCompletions;
        let frame = || {
            SseFrame {
            event: None,
            data: Some(
                r#"{"choices":[{"delta":{"reasoning_content":{"secret":"not leaked"}},"finish_reason":"stop"}]}"#
                    .to_string(),
            ),
        }
        };

        let mut ordinary = ProviderStreamParser::new(contract, false);
        assert!(ordinary.push_frame(frame()).unwrap().is_empty());
        assert!(ordinary.finish().unwrap().blocks.is_empty());

        let mut local = ProviderStreamParser::new(contract, false).capture_openai_reasoning(true);
        let error = local.push_frame(frame()).unwrap_err().to_string();
        assert!(
            error.contains("delta.reasoning_content must be a string"),
            "{error}"
        );
        assert!(!error.contains("secret"), "{error}");

        let mut oversized =
            ProviderStreamParser::new(contract, false).capture_openai_reasoning(true);
        let frame = SseFrame {
            event: None,
            data: Some(
                serde_json::json!({
                    "choices": [{
                        "delta": {"reasoning_content": "x".repeat(REASONING_BUFFER_CAP + 1)},
                        "finish_reason": "stop",
                    }]
                })
                .to_string(),
            ),
        };
        let error = oversized.push_frame(frame).unwrap_err().to_string();
        assert!(
            error.contains("delta.reasoning_content exceeded 4194304 bytes"),
            "{error}"
        );
    }

    #[test]
    fn responses_opaque_reasoning_has_an_aggregate_cap_without_double_counting() {
        let mut parser = ProviderStreamParser::new(RequestContract::OpenAiResponses, false);
        for size in [2_200_000, 3_000_000, 1_000_000, 2_200_000] {
            let item = serde_json::json!({"type":"response.output_item.done", "item": {
                "type":"reasoning", "id":"rs_first", "encrypted_content":"x".repeat(size), "summary":[]
            }});
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(item.to_string()),
                })
                .unwrap();
            let ProviderState::ChatGpt(state) = &parser.state else {
                unreachable!()
            };
            assert_eq!(state.reasoning_item_order, ["rs_first"]);
            assert_eq!(
                state.reasoning_item_bytes,
                serde_json::to_vec(&item["item"]).unwrap().len()
            );
        }
        let second = serde_json::json!({"type":"response.output_item.done", "item": {
            "type":"reasoning", "id":"rs_second", "encrypted_content":"y".repeat(2_200_000), "summary":[]
        }});
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(second.to_string()),
            })
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("opaque reasoning items exceeded buffer cap")
        );
        let ProviderState::ChatGpt(state) = &parser.state else {
            unreachable!()
        };
        assert_eq!(state.reasoning_items.len(), 1);
        assert!(state.reasoning_item_bytes < REASONING_BUFFER_CAP);
    }

    #[test]
    fn responses_large_terminal_frames_preserve_text_usage_and_reasoning() {
        let encrypted = "x".repeat(300_000);
        let terminal = serde_json::json!({
            "type": "response.completed",
            "response": {
                "status": "completed",
                "usage": {"input_tokens": 17, "output_tokens": 9},
                "output": [{"type": "reasoning", "id": "rs_large",
                    "encrypted_content": encrypted, "summary": []}]
            }
        });
        let wire = format!(
            "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"visible answer\"}}\n\nevent: response.completed\ndata: {terminal}\n\n"
        );
        assert!(wire.len() > 256_000);
        assert!(SseDecoder::new(256_000).push(wire.as_bytes()).is_err());
        for contract in [
            RequestContract::ChatGptResponses,
            RequestContract::OpenAiResponses,
        ] {
            for chunk_size in [4093, wire.len()] {
                let mut decoder = SseDecoder::new(sse_event_cap(contract));
                let mut parser = ProviderStreamParser::new(contract, false);
                let mut updates = Vec::new();
                for chunk in wire.as_bytes().chunks(chunk_size) {
                    for frame in decoder.push(chunk).unwrap() {
                        updates.extend(parser.push_frame(frame).unwrap());
                    }
                }
                for frame in decoder.finish().unwrap() {
                    updates.extend(parser.push_frame(frame).unwrap());
                }
                let parsed = parser.finish().unwrap();
                assert_eq!(parsed.stop_reason.as_deref(), Some("completed"));
                assert_eq!(parsed.usage.input, 17);
                assert_eq!(parsed.usage.output, 9);
                assert_eq!(
                    updates,
                    vec![StreamUpdate::TextDelta("visible answer".into())]
                );
                assert!(parsed.blocks.iter().any(|block| matches!(block,
                    Block::Text { text } if text == "visible answer")));
                let reasoning = parsed.blocks.iter().find_map(|block| match block {
                    Block::ResponsesReasoning { item } => Some(item),
                    _ => None,
                });
                if contract == RequestContract::OpenAiResponses {
                    assert_eq!(reasoning.unwrap()["encrypted_content"], encrypted);
                } else {
                    assert!(reasoning.is_none());
                }
            }
        }
    }

    #[test]
    fn anthropic_large_signature_frames_preserve_thinking_signature() {
        let contract = RequestContract::AnthropicMessages;
        let signature = format!("{}tail", "s".repeat(300_000));
        let frames = [
            (
                "message_start",
                serde_json::json!({"type":"message_start","message":{"usage":{}}}),
            ),
            (
                "content_block_start",
                serde_json::json!({"type":"content_block_start","index":0,
                "content_block":{"type":"thinking","thinking":"","signature":""}}),
            ),
            (
                "content_block_delta",
                serde_json::json!({"type":"content_block_delta","index":0,
                "delta":{"type":"signature_delta","signature":&signature[..300_000]}}),
            ),
            (
                "content_block_delta",
                serde_json::json!({"type":"content_block_delta","index":0,
                "delta":{"type":"signature_delta","signature":"tail"}}),
            ),
            (
                "content_block_stop",
                serde_json::json!({"type":"content_block_stop","index":0}),
            ),
            (
                "content_block_start",
                serde_json::json!({"type":"content_block_start","index":1,
                "content_block":{"type":"text","text":""}}),
            ),
            (
                "content_block_delta",
                serde_json::json!({"type":"content_block_delta","index":1,
                "delta":{"type":"text_delta","text":"visible answer"}}),
            ),
            (
                "content_block_stop",
                serde_json::json!({"type":"content_block_stop","index":1}),
            ),
            (
                "message_delta",
                serde_json::json!({"type":"message_delta",
                "delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}}),
            ),
            ("message_stop", serde_json::json!({"type":"message_stop"})),
        ];
        let wire = frames
            .iter()
            .map(|(event, data)| format!("event: {event}\ndata: {data}\n\n"))
            .collect::<String>();
        assert!(SseDecoder::new(256_000).push(wire.as_bytes()).is_err());
        for chunk_size in [4093, wire.len()] {
            let mut decoder = SseDecoder::new(sse_event_cap(contract));
            let mut parser = ProviderStreamParser::new(contract, false);
            for chunk in wire.as_bytes().chunks(chunk_size) {
                for frame in decoder.push(chunk).unwrap() {
                    parser.push_frame(frame).unwrap();
                }
            }
            for frame in decoder.finish().unwrap() {
                parser.push_frame(frame).unwrap();
            }
            let parsed = parser.finish().unwrap();
            assert_eq!(parsed.stop_reason.as_deref(), Some("end_turn"));
            assert_eq!(parsed.usage.output, 9);
            assert!(matches!(&parsed.blocks[..], [
                Block::Thinking { text, signature: Some(sig) },
                Block::Text { text: answer },
            ] if text.is_empty() && *sig == signature && answer == "visible answer"));
        }
    }

    #[test]
    fn responses_event_caps_still_reject_oversized_frames_and_tool_arguments() {
        for contract in [
            RequestContract::AnthropicMessages,
            RequestContract::OpenAiChatCompletions,
            RequestContract::ChatGptResponses,
            RequestContract::OpenAiResponses,
        ] {
            let cap = sse_event_cap(contract);
            assert_eq!(
                cap,
                if contract == RequestContract::OpenAiChatCompletions {
                    256_000
                } else {
                    4 * 1024 * 1024
                }
            );
            let mut decoder = SseDecoder::new(cap);
            assert!(
                decoder
                    .push(&vec![b'x'; cap + 5])
                    .unwrap_err()
                    .to_string()
                    .contains(&format!("event exceeded {cap} bytes"))
            );
        }
        let oversized =
            serde_json::json!({"content":"x".repeat(TOOL_ARGUMENT_BUFFER_CAP)}).to_string();
        for contract in [
            RequestContract::ChatGptResponses,
            RequestContract::OpenAiResponses,
        ] {
            let mut parser = ProviderStreamParser::new(contract, false);
            let added = serde_json::json!({"type":"response.output_item.added", "item": {
                "type":"function_call", "id":"fc_initial", "call_id":"call_initial",
                "name":"write_file", "arguments":oversized}});
            assert!(
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(added.to_string())
                    })
                    .unwrap_err()
                    .to_string()
                    .contains("tool arguments exceeded buffer cap")
            );
            assert!(
                parse_tool_arguments(contract, "finalize", "oversized", &oversized)
                    .unwrap_err()
                    .to_string()
                    .contains("tool arguments exceeded buffer cap")
            );
            let wire = format!(
                "data: {}\n\ndata: {}\n\n",
                serde_json::json!({"type":"response.output_item.added", "item": {
                    "type":"function_call", "id":"fc_large", "call_id":"call_large",
                    "name":"write_file", "arguments":""}}),
                serde_json::json!({"type":"response.function_call_arguments.done",
                    "item_id":"fc_large", "arguments":"x".repeat(TOOL_ARGUMENT_BUFFER_CAP + 1)})
            );
            let mut decoder = SseDecoder::new(sse_event_cap(contract));
            let mut parser = ProviderStreamParser::new(contract, false);
            let mut frames = decoder.push(wire.as_bytes()).unwrap().into_iter();
            parser.push_frame(frames.next().unwrap()).unwrap();
            assert!(
                parser
                    .push_frame(frames.next().unwrap())
                    .unwrap_err()
                    .to_string()
                    .contains("tool arguments exceeded buffer cap")
            );
        }
    }

    #[test]
    fn openai_responses_keeps_latest_encrypted_reasoning_snapshot() {
        let mut parser = ProviderStreamParser::new(RequestContract::OpenAiResponses, false);
        for (event, data) in [
            (
                "response.output_item.added",
                r#"{"type":"response.output_item.added","item":{"type":"reasoning","id":"rs_1","summary":[]}}"#,
            ),
            (
                "response.output_item.done",
                r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","encrypted_content":"gAAAAAB-first","summary":[],"content":null}}"#,
            ),
            (
                "response.output_item.added",
                r#"{"type":"response.output_item.added","item":{"type":"message","id":"msg_1","role":"assistant","content":[]}}"#,
            ),
            (
                "response.output_text.delta",
                r#"{"type":"response.output_text.delta","item_id":"msg_1","delta":"I am","obfuscation":"x1"}"#,
            ),
            (
                "response.output_text.done",
                r#"{"type":"response.output_text.done","item_id":"msg_1","text":"I am"}"#,
            ),
            (
                "response.completed",
                r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","id":"rs_1","encrypted_content":"gAAAAAB-second","summary":[],"content":null},{"type":"message","id":"msg_1","role":"assistant","content":[{"type":"output_text","text":"I am"}]}]}}"#,
            ),
        ] {
            parser
                .push_frame(SseFrame {
                    event: Some(event.to_string()),
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        let reasoning: Vec<_> = parsed
            .blocks
            .iter()
            .filter_map(|block| match block {
                Block::ResponsesReasoning { item } => Some(item),
                _ => None,
            })
            .collect();
        assert_eq!(reasoning.len(), 1);
        assert_eq!(reasoning[0]["encrypted_content"], "gAAAAAB-second");
        assert!(
            parsed
                .blocks
                .iter()
                .any(|block| matches!(block, Block::Text { text } if text == "I am"))
        );
    }

    #[test]
    fn openai_responses_reasoning_terminal_replacements_share_one_budget() {
        for event in ["response.completed", "response.done"] {
            let mut parser = ProviderStreamParser::new(RequestContract::OpenAiResponses, false);
            for (id, size) in [("rs_first", 1_000_000), ("rs_second", 3_000_000)] {
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(
                            serde_json::json!({
                                "type": "response.output_item.done",
                                "item": {"type": "reasoning", "id": id,
                                    "encrypted_content": "x".repeat(size), "summary": []}
                            })
                            .to_string(),
                        ),
                    })
                    .unwrap();
            }
            let mut output = serde_json::json!([
                {"type": "reasoning", "id": "rs_first",
                    "encrypted_content": "y".repeat(3_000_000), "summary": []},
                {"type": "reasoning", "id": "rs_new",
                    "encrypted_content": "new", "summary": []},
                {"type": "reasoning", "id": "rs_second",
                    "encrypted_content": "z".repeat(1_000_000), "summary": []}
            ]);
            let expected = vec![output[0].clone(), output[2].clone(), output[1].clone()];
            if event == "response.done" {
                output.as_array_mut().unwrap().reverse();
            }
            let wire = format!(
                "event: {event}\ndata: {}\n\n",
                serde_json::json!({
                    "type": event, "response": {"status": "completed", "output": output}
                })
            );
            let mut decoder = SseDecoder::new(sse_event_cap(RequestContract::OpenAiResponses));
            for chunk in wire.as_bytes().chunks(4093) {
                for frame in decoder.push(chunk).unwrap() {
                    parser.push_frame(frame).unwrap();
                }
            }
            for frame in decoder.finish().unwrap() {
                parser.push_frame(frame).unwrap();
            }
            let ProviderState::ChatGpt(state) = &parser.state else {
                unreachable!()
            };
            assert_eq!(
                state.reasoning_item_order,
                ["rs_first", "rs_second", "rs_new"]
            );
            assert_eq!(
                state.reasoning_item_bytes,
                output
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| serde_json::to_vec(item).unwrap().len())
                    .sum::<usize>()
            );
            let parsed = parser.finish().unwrap();
            let items = parsed
                .blocks
                .iter()
                .map(|block| match block {
                    Block::ResponsesReasoning { item } => item.clone(),
                    _ => panic!("unexpected block"),
                })
                .collect::<Vec<_>>();
            assert!(items == expected, "terminal snapshot was not retained");
        }
    }

    #[test]
    fn openai_responses_reasoning_terminal_rejects_invalid_snapshots_without_mutation() {
        for event in ["response.completed", "response.done"] {
            for invalid in [
                "overflow",
                "duplicate",
                "placeholder_first",
                "placeholder_last",
                "unfinished_tool",
            ] {
                let original = serde_json::json!({"type": "reasoning", "id": "rs_first",
                    "encrypted_content": "original", "summary": []});
                let mut parser = ProviderStreamParser::new(RequestContract::OpenAiResponses, false);
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(
                            serde_json::json!({
                                "type": "response.output_item.done", "item": original
                            })
                            .to_string(),
                        ),
                    })
                    .unwrap();
                let replacement = serde_json::json!({"type": "reasoning", "id": "rs_first",
                    "encrypted_content": "replacement", "summary": []});
                let placeholder =
                    serde_json::json!({"type": "reasoning", "id": "rs_first", "summary": []});
                let output = match invalid {
                    "duplicate" => serde_json::json!([replacement, replacement]),
                    "placeholder_first" => serde_json::json!([placeholder, replacement]),
                    "placeholder_last" => serde_json::json!([replacement, placeholder]),
                    "unfinished_tool" => {
                        parser.push_frame(SseFrame {
                            event: None,
                            data: Some(serde_json::json!({"type": "response.output_item.added", "item": {
                                "type": "function_call", "id": "fc_pending", "call_id": "call_pending",
                                "name": "todo_read", "arguments": ""}}).to_string()),
                        }).unwrap();
                        serde_json::json!([replacement])
                    }
                    "overflow" => {
                        parser.push_frame(SseFrame {
                            event: None,
                            data: Some(serde_json::json!({"type": "response.output_item.done", "item": {
                                "type": "reasoning", "id": "rs_omitted", "summary": [],
                                "encrypted_content": "y".repeat(2_200_000)}}).to_string()),
                        }).unwrap();
                        serde_json::json!([{"type": "reasoning", "id": "rs_first",
                            "encrypted_content": "x".repeat(2_200_000), "summary": []}])
                    }
                    _ => unreachable!(),
                };
                let ProviderState::ChatGpt(state) = &parser.state else {
                    unreachable!()
                };
                let original_items = state.reasoning_items.clone();
                let original_order = state.reasoning_item_order.clone();
                let original_bytes = state.reasoning_item_bytes;
                let wire = format!(
                    "event: {event}\ndata: {}\n\n",
                    serde_json::json!({
                        "type": event, "response": {"status": "completed", "output": output}
                    })
                );
                let mut decoder = SseDecoder::new(sse_event_cap(RequestContract::OpenAiResponses));
                let frame = decoder.push(wire.as_bytes()).unwrap().pop().unwrap();
                let error = parser.push_frame(frame).unwrap_err().to_string();
                let expected = match invalid {
                    "overflow" => "opaque reasoning items exceeded buffer cap",
                    "unfinished_tool" => {
                        "completed response omitted an unfinished streamed function item"
                    }
                    _ => "duplicate final reasoning item",
                };
                assert!(error.contains(expected), "{invalid}: {error}");
                let ProviderState::ChatGpt(state) = &parser.state else {
                    unreachable!()
                };
                assert!(
                    state.reasoning_items == original_items,
                    "{invalid}: rejected snapshot changed retained reasoning"
                );
                assert_eq!(state.reasoning_item_order, original_order);
                assert_eq!(state.reasoning_item_bytes, original_bytes);
                assert!(!state.completed);
                assert!(!state.response_reconciled);
                assert!(parser.finish().is_err());
            }
        }
    }

    #[test]
    fn openai_responses_reasoning_replacements_count_serialized_bytes_at_the_cap() {
        let contract = RequestContract::OpenAiResponses;
        let mut state = ChatGptState::default();
        let omitted = serde_json::json!({"type": "reasoning", "id": "rs_omitted",
            "encrypted_content": "retained", "summary": []});
        let mut replacement = serde_json::json!({"type": "reasoning", "id": "rs_replaced",
            "encrypted_content": "é\n\"\\", "summary": []});
        let overhead = serde_json::to_vec(&omitted).unwrap().len()
            + serde_json::to_vec(&replacement).unwrap().len();
        let padding = "x".repeat(REASONING_BUFFER_CAP - overhead);
        let mut encrypted = replacement["encrypted_content"]
            .as_str()
            .unwrap()
            .to_string();
        encrypted.push_str(&padding);
        replacement["encrypted_content"] = Value::String(encrypted);
        capture_openai_reasoning_items(
            contract,
            "test",
            &mut state,
            [
                omitted.as_object().unwrap(),
                replacement.as_object().unwrap(),
            ],
        )
        .unwrap();
        assert_eq!(state.reasoning_item_bytes, REASONING_BUFFER_CAP);
        let mut over = replacement.clone();
        let mut encrypted = over["encrypted_content"].as_str().unwrap().to_string();
        encrypted.push('x');
        over["encrypted_content"] = Value::String(encrypted);
        let error = capture_openai_reasoning_items(
            contract,
            "test",
            &mut state,
            [over.as_object().unwrap()],
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("opaque reasoning items exceeded buffer cap"),
            "{error}"
        );
        assert!(state.reasoning_items["rs_replaced"] == replacement);
        assert_eq!(state.reasoning_item_bytes, REASONING_BUFFER_CAP);
        let smaller = serde_json::json!({"type": "reasoning", "id": "rs_replaced",
            "encrypted_content": "smaller", "summary": []});
        capture_openai_reasoning_items(
            contract,
            "test",
            &mut state,
            [smaller.as_object().unwrap()],
        )
        .unwrap();
        assert_eq!(state.reasoning_item_order, ["rs_omitted", "rs_replaced"]);
        assert!(state.reasoning_items["rs_omitted"] == omitted);
        assert_eq!(
            state.reasoning_item_bytes,
            serde_json::to_vec(&omitted).unwrap().len()
                + serde_json::to_vec(&smaller).unwrap().len()
        );
    }

    #[test]
    fn openai_responses_invalid_reasoning_copies_do_not_erase_retained_items() {
        let original = serde_json::json!({"type": "reasoning", "id": "rs_retained",
            "encrypted_content": "valid", "summary": []});
        for invalid in [
            serde_json::json!({"type": "reasoning", "id": "rs_retained", "summary": []}),
            serde_json::json!({"type": "reasoning", "id": "rs_retained", "encrypted_content": null}),
            serde_json::json!({"type": "reasoning", "id": "rs_retained", "encrypted_content": ""}),
            serde_json::json!({"type": "reasoning", "id": "rs_retained", "encrypted_content": 42}),
            serde_json::json!({"type": "reasoning", "encrypted_content": "invalid"}),
            serde_json::json!({"type": "reasoning", "id": " \t", "encrypted_content": "invalid"}),
        ] {
            let mut parser = ProviderStreamParser::new(RequestContract::OpenAiResponses, false);
            for data in [
                serde_json::json!({"type": "response.output_item.done", "item": original}),
                serde_json::json!({"type": "response.output_item.done", "item": invalid}),
                serde_json::json!({"type": "response.completed", "response": {"status": "completed", "output": [invalid]}}),
            ] {
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(data.to_string()),
                    })
                    .unwrap();
            }
            let ProviderState::ChatGpt(state) = &parser.state else {
                unreachable!()
            };
            assert_eq!(state.reasoning_item_order, ["rs_retained"]);
            assert_eq!(
                state.reasoning_item_bytes,
                serde_json::to_vec(&original).unwrap().len()
            );
            assert!(matches!(parser.finish().unwrap().blocks.as_slice(),
                [Block::ResponsesReasoning { item }] if *item == original));
        }
    }

    #[test]
    fn responses_incomplete_terminals_do_not_replace_streamed_reasoning() {
        for contract in [
            RequestContract::OpenAiResponses,
            RequestContract::ChatGptResponses,
        ] {
            for reason in ["max_output_tokens", "content_filter"] {
                let original = serde_json::json!({"type": "reasoning", "id": "rs_streamed",
                    "encrypted_content": "streamed", "summary": []});
                let mut parser = ProviderStreamParser::new(contract, false);
                for data in [
                    serde_json::json!({"type": "response.output_item.done", "item": original}),
                    serde_json::json!({"type": "response.incomplete", "response": {
                        "status": "incomplete", "incomplete_details": {"reason": reason},
                        "output": [{"type": "reasoning", "id": "rs_streamed", "encrypted_content": "untrusted-terminal"}]}}),
                ] {
                    parser
                        .push_frame(SseFrame {
                            event: None,
                            data: Some(data.to_string()),
                        })
                        .unwrap();
                }
                let ProviderState::ChatGpt(state) = &parser.state else {
                    unreachable!()
                };
                if contract == RequestContract::OpenAiResponses && reason == "max_output_tokens" {
                    assert_eq!(
                        state.reasoning_item_bytes,
                        serde_json::to_vec(&original).unwrap().len()
                    );
                    assert!(matches!(parser.finish().unwrap().blocks.as_slice(),
                        [Block::ResponsesReasoning { item }] if *item == original));
                } else {
                    assert!(state.reasoning_items.is_empty());
                    assert!(state.reasoning_item_order.is_empty());
                    assert_eq!(state.reasoning_item_bytes, 0);
                    assert!(parser.finish().unwrap().blocks.is_empty());
                }
            }
        }
    }

    #[test]
    fn openai_responses_preserves_encrypted_reasoning_but_ignores_placeholders() {
        let mut parser = ProviderStreamParser::new(RequestContract::OpenAiResponses, false);
        for data in [
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_1","summary":[]}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","id":"rs_1","encrypted_content":"encrypted-state","summary":[]}]}}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::ResponsesReasoning { item }]
                if item["id"] == "rs_1"
                    && item["encrypted_content"] == "encrypted-state"
        ));

        let mut filtered = ProviderStreamParser::new(RequestContract::OpenAiResponses, false);
        for data in [
            r#"{"type":"response.output_item.done","item":{"type":"reasoning","id":"rs_filtered","encrypted_content":"filtered-state","summary":[]}}"#,
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[]}}"#,
        ] {
            filtered
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = filtered.finish().unwrap();
        assert_eq!(
            parsed.stop_reason.as_deref(),
            Some("incomplete:content_filter")
        );
        assert!(parsed.blocks.is_empty(), "{:?}", parsed.blocks);

        let mut chatgpt = ProviderStreamParser::new(RequestContract::ChatGptResponses, false);
        chatgpt
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"reasoning","id":"rs_1","encrypted_content":"encrypted-state","summary":[]}]}}"#
                        .to_string(),
                ),
            })
            .unwrap();
        assert!(chatgpt.finish().unwrap().blocks.is_empty());
    }

    #[test]
    fn compatible_stream_errors_retain_bounded_classification_fields() {
        for contract in [
            RequestContract::AnthropicMessages,
            RequestContract::OpenAiChatCompletions,
        ] {
            for (code, message, retry) in [
                ("1234", "Internal network failure", true),
                ("9999", "unrecognized failure", true),
                ("invalid_api_key", "try again", false),
                ("usage_limit_reached", "quota exhausted", false),
                ("invalid_request_error", "invalid request; try again", false),
                ("permission_error", "try again later", false),
                ("insufficient_quota", "try again later", false),
            ] {
                let mut parser = ProviderStreamParser::new(contract, false);
                let error = parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(
                            serde_json::json!({"error":{"code":code,"message":message}})
                                .to_string(),
                        ),
                    })
                    .unwrap_err()
                    .to_string();
                assert!(error.contains(code), "{error}");
                assert_eq!(
                    crate::orchestrator::classify_stream_error(&error).retry,
                    retry,
                    "{error}"
                );
            }
            let mut parser = ProviderStreamParser::new(contract, false);
            let error = parser.push_frame(SseFrame {
                event: None,
                data: Some(serde_json::json!({"error":{
                    "code":"1234", "message":"\u{1b}\n".repeat(2000), "untrusted_extra":"not retained"
                }}).to_string()),
            }).unwrap_err().to_string();
            assert!(error.len() < 800, "{}", error.len());
            assert!(!error.contains("not retained"));
            assert!(!error.contains('\u{1b}'));
        }
    }

    #[test]
    fn chatgpt_failed_response_preserves_bounded_retry_message() {
        let contract = RequestContract::ChatGptResponses;
        let mut parser = ProviderStreamParser::new(contract, false);
        let error = parser
            .push_frame(SseFrame {
                event: Some("response.failed".to_string()),
                data: Some(
                    r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"An error occurred while processing your request. You can retry your request, or contact us through our help center."}}}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("server_error"), "{error}");
        assert!(error.contains("retry your request"), "{error}");
        assert!(error.len() < 700, "{error}");

        let mut parser = ProviderStreamParser::new(contract, false);
        let error = parser
            .push_frame(SseFrame {
                event: Some("response.failed".to_string()),
                data: Some(
                    r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"The request could not be completed."}}}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("server_error"), "{error}");

        let mut parser = ProviderStreamParser::new(contract, false);
        let long_message = "x".repeat(2_000);
        let error = parser
            .push_frame(SseFrame {
                event: Some("response.failed".to_string()),
                data: Some(
                    serde_json::json!({
                        "type": "response.failed",
                        "response": {"error": {"message": long_message}}
                    })
                    .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.len() < 700, "{}", error.len());
        assert!(error.ends_with('…'), "{error}");
    }

    #[test]
    fn chatgpt_requires_added_item_before_deltas_and_complete_final_call() {
        let contract = RequestContract::ChatGptResponses;
        let mut parser = ProviderStreamParser::new(contract, false);
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{}"}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown function item"), "{error}");

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.created","response":{"id":"r_1"}}"#,
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file"}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":"}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"path\":\"README.md\"}"}"#,
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":2,"output_tokens":1},"output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"README.md\"}"}]}}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert_eq!(parsed.unknown_events, 1);
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::ToolUse { id, name, input }]
                if id == "call_1" && name == "read_file" && input["path"] == "README.md"
        ));

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1"}}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{}"}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","id":"fc_1","name":"read_file","arguments":"{}"}]}}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("missing output call_id"), "{error}");

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file"}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":\"README"}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"path\":\"Cargo.toml\"}"}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("conflict with streamed prefix"), "{error}");

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file"}}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"path\":\"README.md\"}"}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","id":"fc_1","call_id":"call_2","name":"write_file","arguments":"{\"path\":\"README.md\"}"}]}}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("conflicts with streamed state"), "{error}");

        // A terminal event that omits an already finalized function item is
        // accepted — observed with gpt-5.6 models on the ChatGPT backend.
        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file"}}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{}"}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[]}}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::ToolUse { id, name, .. }] if id == "call_1" && name == "read_file"
        ));

        // output_item.done alone finalizes a call when arguments.done never
        // arrives and the terminal output omits the item.
        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file"}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":"}"#,
            r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"README.md\"}"}}"#,
            r#"{"type":"response.completed","response":{"status":"completed","output":[]}}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::ToolUse { id, name, input }]
                if id == "call_1" && name == "read_file" && input["path"] == "README.md"
        ));

        // output_item.done that contradicts streamed argument prefixes stays fatal.
        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file"}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":\"README"}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.output_item.done","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file","arguments":"{\"path\":\"Cargo.toml\"}"}}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("conflicts with streamed state"), "{error}");

        // An item that never finished anywhere is still a protocol violation.
        let mut parser = ProviderStreamParser::new(contract, false);
        parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read_file"}}"#
                        .to_string(),
                ),
            })
            .unwrap();
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.completed","response":{"status":"completed","output":[]}}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("omitted an unfinished streamed function item"),
            "{error}"
        );

        for terminal in [
            r#"{"type":"response.incomplete","response":{"status":"incomplete","output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file","arguments":"{\"path\":\"README.md\"}"}]}}"#,
            r#"{"type":"response.incomplete","response":{"output":[]}}"#,
            r#"{"type":"response.completed","response":{"status":"incomplete","output":[]}}"#,
        ] {
            let mut parser = ProviderStreamParser::new(contract, false);
            for data in [
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file"}}"#,
                r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"path\":\"README.md\"}"}"#,
                terminal,
            ] {
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(data.to_string()),
                    })
                    .unwrap();
            }
            let parsed = parser.finish().unwrap();
            assert_eq!(parsed.stop_reason.as_deref(), Some("incomplete"));
            assert!(matches!(
                parsed.blocks.as_slice(),
                [Block::ToolUse { id, name, input }]
                    if id == "call_1"
                        && name == "write_file"
                        && input["path"] == "README.md"
            ));
        }

        // A function call truncated by an incomplete response is not executable,
        // even if the terminal snapshot contains a syntactically complete-looking
        // version. Discard it and let the agent issue a fresh request.
        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file"}}"#,
            r#"{"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":\"README"}"#,
            r#"{"type":"response.incomplete","response":{"status":"incomplete","output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file","arguments":"{\"path\":\"README.md\"}"}]}}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert_eq!(parsed.stop_reason.as_deref(), Some("incomplete"));
        assert!(parsed.blocks.is_empty(), "{:?}", parsed.blocks);

        // The provider can also stop before producing any output item. This is
        // a recoverable terminal response, not a malformed SSE stream.
        let mut parser = ProviderStreamParser::new(contract, false);
        parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[]}}"#
                        .to_string(),
                ),
            })
            .unwrap();
        let parsed = parser.finish().unwrap();
        assert_eq!(
            parsed.stop_reason.as_deref(),
            Some("incomplete:max_output_tokens")
        );
        assert!(parsed.blocks.is_empty());

        let mut parser = ProviderStreamParser::new(contract, false);
        parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[]}}"#
                        .to_string(),
                ),
            })
            .unwrap();
        let parsed = parser.finish().unwrap();
        assert_eq!(
            parsed.stop_reason.as_deref(),
            Some("incomplete:content_filter")
        );
        assert!(parsed.blocks.is_empty());

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_text.delta","delta":"filtered draft"}"#,
            r#"{"type":"response.output_text.done","text":"filtered draft"}"#,
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[]}}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert_eq!(
            parsed.stop_reason.as_deref(),
            Some("incomplete:content_filter")
        );
        assert!(parsed.blocks.is_empty());

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file"}}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"path\":\"README.md\"}"}"#,
            r#"{"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file","arguments":"{\"path\":\"README.md\"}"}]}}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert_eq!(
            parsed.stop_reason.as_deref(),
            Some("incomplete:content_filter")
        );
        assert!(parsed.blocks.is_empty());

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file"}}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"path\":\"README.md\"}"}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.completed","response":{"status":"failed","output":[]}}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("terminal status was not usable"), "{error}");

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file"}}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"path\":\"README.md\"}"}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.incomplete","response":{"status":"completed","output":[]}}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("conflicted with response status"), "{error}");

        for unfinished_event in [
            r#"{"type":"response.output_text.delta","delta":"partial"}"#,
            r#"{"type":"response.reasoning_summary_text.delta","delta":"partial"}"#,
        ] {
            let mut parser = ProviderStreamParser::new(contract, false);
            for data in [
                unfinished_event,
                r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file"}}"#,
                r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"path\":\"README.md\"}"}"#,
                r#"{"type":"response.incomplete","response":{"status":"incomplete","output":[]}}"#,
            ] {
                parser
                    .push_frame(SseFrame {
                        event: None,
                        data: Some(data.to_string()),
                    })
                    .unwrap();
            }
            let parsed = parser.finish().unwrap();
            assert_eq!(parsed.stop_reason.as_deref(), Some("incomplete"));
            assert!(matches!(
                parsed.blocks.as_slice(),
                [Block::ToolUse { id, name, input }]
                    if id == "call_1"
                        && name == "write_file"
                        && input["path"] == "README.md"
            ));
        }

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file"}}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"path\":\"README.md\"}"}"#,
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser.finish().unwrap_err().to_string();
        assert!(error.contains("unexpected EOF"), "{error}");

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file"}}"#,
            r#"{"type":"response.function_call_arguments.done","item_id":"fc_1","arguments":"{\"path\":\"README.md\"}"}"#,
            "[DONE]",
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let error = parser.finish().unwrap_err().to_string();
        assert!(
            error.contains("completed response terminal event"),
            "{error}"
        );

        let mut parser = ProviderStreamParser::new(contract, false);
        for data in [
            r#"{"type":"response.output_text.delta","delta":"complete text"}"#,
            "[DONE]",
        ] {
            parser
                .push_frame(SseFrame {
                    event: None,
                    data: Some(data.to_string()),
                })
                .unwrap();
        }
        let parsed = parser.finish().unwrap();
        assert!(matches!(
            parsed.blocks.as_slice(),
            [Block::Text { text }] if text == "complete text"
        ));

        let mut parser = ProviderStreamParser::new(contract, false);
        parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.completed","response":{"status":"completed"}}"#
                        .to_string(),
                ),
            })
            .unwrap();
        let error = parser
            .push_frame(SseFrame {
                event: None,
                data: Some(
                    r#"{"type":"response.output_item.added","item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"write_file"}}"#
                        .to_string(),
                ),
            })
            .unwrap_err()
            .to_string();
        assert!(error.contains("after stream completion"), "{error}");
    }

    #[test]
    fn protocol_error_labels_are_bounded_and_do_not_echo_payloads() {
        let event = format!("{} secret-token", "x".repeat(200));
        let mut parser = ProviderStreamParser::new(RequestContract::ChatGptResponses, false);
        let error = parser
            .push_frame(SseFrame {
                event: Some(event),
                data: Some(r#"{"type":"different"}"#.to_string()),
            })
            .unwrap_err()
            .to_string();
        assert!(error.len() < 180, "{error}");
        assert!(!error.contains("secret-token"), "{error}");
    }

    #[test]
    fn decodes_split_mixed_delimiters_comments_and_multiline_data() {
        let mut decoder = SseDecoder::new(1024);
        assert!(
            decoder
                .push(b": keep-alive\r\nevent: update\r\nda")
                .unwrap()
                .is_empty()
        );
        let frames = decoder
            .push(b"ta: first\r\ndata: second\r\n\ndata: third\n\n")
            .unwrap();
        assert_eq!(
            frames,
            vec![
                SseFrame {
                    event: Some("update".to_string()),
                    data: Some("first\nsecond".to_string()),
                },
                SseFrame {
                    event: None,
                    data: Some("third".to_string()),
                },
            ]
        );
    }

    #[test]
    fn accepts_comment_keepalive_and_final_unterminated_frame() {
        let mut decoder = SseDecoder::new(1024);
        let frames = decoder.push(b": ping\n\ndata: final").unwrap();
        assert_eq!(
            frames,
            vec![SseFrame {
                event: None,
                data: None
            }]
        );
        assert_eq!(
            decoder.finish().unwrap(),
            vec![SseFrame {
                event: None,
                data: Some("final".to_string()),
            }]
        );
    }

    #[test]
    fn rejects_oversized_and_non_utf8_frames_without_echoing_payload() {
        let mut decoder = SseDecoder::new(4);
        let error = decoder.push(b"data: secret").unwrap_err().to_string();
        assert!(error.contains("exceeded 4 bytes"), "{error}");
        assert!(!error.contains("secret"), "{error}");

        let mut decoder = SseDecoder::new(32);
        let error = decoder
            .push(&[b'd', b'a', b't', b'a', b':', 0xff, b'\n', b'\n'])
            .unwrap_err()
            .to_string();
        assert!(error.contains("not valid UTF-8"), "{error}");
    }
}
