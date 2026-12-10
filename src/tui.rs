mod composer;
use composer::wrap_input_visual;

use anyhow::Result;
use crossterm::event::{
    self as cterm_event, EnableBracketedPaste, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, KeyboardEnhancementFlags, MouseEvent, MouseEventKind,
    PushKeyboardEnhancementFlags,
};
use crossterm::terminal::{
    BeginSynchronizedUpdate, Clear as CrosstermClear, ClearType as CrosstermClearType,
    EndSynchronizedUpdate, EnterAlternateScreen,
};
use futures_util::FutureExt as _;
use ratatui::Terminal;
use ratatui::backend::{Backend, CrosstermBackend};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, Text};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap};
use ratatui::{TerminalOptions, Viewport};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tui_markdown::{
    Options as MarkdownOptions, StyleSheet as MarkdownStyleSheet, from_str_with_options,
};

use crate::provider::{curated_provider_models, provider_has_available_credentials};
use crate::{
    Agent, AgentEvent, ApprovalProfile, Choice, ContextMode, EventSink,
    HISTORY_CHAR_BUDGET_END_TURN_PERCENT, LocalAuthSecret, ReasoningMode, ThinkingEffort, Usage,
    canonical_provider_id, clear_secret_string, handle_slash, history_char_budget_with_window,
    load_auth_store, load_provider_catalog, model_context_window, orchestrator::ExternalTelemetry,
    packs, parse_active_runtime_control_sequence, parse_compact_slash, provider_auth_status,
    pseudo_tool_line_opens_payload_block, pseudo_tool_redaction_marker,
    redact_pseudo_tool_protocol_text, resolve_active_provider_id, summarize_call,
    text_line_looks_like_pseudo_tool_payload, text_line_looks_like_pseudo_tool_start,
    text_line_looks_like_pseudo_tool_syntax, tui_git_summary,
};

const INPUT_HISTORY_MAX: usize = 200;
const PATH_SCAN_LIMIT: usize = 20_000;
const PATH_RESULT_LIMIT: usize = 100;
const PATH_DEPTH_LIMIT: usize = 16;
const RENDER_CACHE_MAX_ENTRIES: usize = 2048;
const RENDER_CACHE_MAX_WIDTHS_PER_ENTRY: usize = 2;
const RENDER_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
const VIEWPORT_HEIGHT: u16 = 10;
const COLLAPSED_PREVIEW_LINES: usize = 4;
const TOOL_DENSITY_SEPARATOR_EVERY: usize = 10;
const RG_LINE_TRUNCATE_CELLS: usize = 220;
const TRANSCRIPT_WRAP_GUARD_COLS: u16 = 1;
const INPUT_MAX_PANEL_ROWS: u16 = 24;
const PASTE_WORD_THRESHOLD: usize = 50;
const CONTEXT_BAR_CELLS: usize = 10;
const TRUST_INPUT_BORDER: Color = Color::Indexed(66);
const THINKING_DETAIL_MAX_ROWS: usize = 4;
const THINKING_LINE_DISPLAY_BYTES: usize = 8 * 1024;
const THINKING_UNIT_DISPLAY_CAP: usize = 4096;
const DEFERRED_THINKING_SOURCE_CAP: usize = 4 * 1024 * 1024;
const DEFERRED_THINKING_OMITTED: &str = "[deferred thinking omitted: display source limit]";
const THINKING_UNITS_OMITTED: &str = "[additional thinking lines omitted from display]";

#[derive(Clone, Copy)]
struct TuiTheme {
    thinking_bg: Color,
    thinking_fg: Color,
    thinking_marker: Color,
    steering_bg: Color,
    steering_fg: Color,
    steering_gutter: Color,
}

const DARK_THEME: TuiTheme = TuiTheme {
    thinking_bg: Color::Indexed(235),
    thinking_fg: Color::Gray,
    thinking_marker: Color::Indexed(244),
    steering_bg: Color::Indexed(236),
    steering_fg: Color::Indexed(215),
    steering_gutter: Color::Indexed(214),
};
const LIGHT_THEME: TuiTheme = TuiTheme {
    thinking_bg: Color::Indexed(255),
    thinking_fg: Color::Indexed(238),
    thinking_marker: Color::Indexed(244),
    steering_bg: Color::Indexed(254),
    steering_fg: Color::Indexed(94),
    steering_gutter: Color::Indexed(130),
};

fn indexed_background_is_light(index: u8) -> bool {
    let (red, green, blue) = match index {
        0..=15 => [
            (0, 0, 0),
            (128, 0, 0),
            (0, 128, 0),
            (128, 128, 0),
            (0, 0, 128),
            (128, 0, 128),
            (0, 128, 128),
            (192, 192, 192),
            (128, 128, 128),
            (255, 0, 0),
            (0, 255, 0),
            (255, 255, 0),
            (0, 0, 255),
            (255, 0, 255),
            (0, 255, 255),
            (255, 255, 255),
        ][index as usize],
        16..=231 => {
            let cube = index - 16;
            let channel = |value: u8| match value {
                0 => 0,
                value => 55 + value * 40,
            };
            (
                channel(cube / 36),
                channel(cube % 36 / 6),
                channel(cube % 6),
            )
        }
        232..=255 => {
            let gray = 8 + (index - 232) * 10;
            (gray, gray, gray)
        }
    };
    (u32::from(red) * 299 + u32::from(green) * 587 + u32::from(blue) * 114) / 1_000 >= 150
}

fn resolve_tui_theme(theme: Option<&str>, colorfgbg: Option<&str>) -> TuiTheme {
    match theme.map(str::trim).map(str::to_ascii_lowercase).as_deref() {
        Some("light") => LIGHT_THEME,
        Some("dark") => DARK_THEME,
        _ => colorfgbg
            .and_then(|value| value.rsplit(';').next())
            .and_then(|value| value.trim().parse::<u8>().ok())
            .filter(|background| indexed_background_is_light(*background))
            .map_or(DARK_THEME, |_| LIGHT_THEME),
    }
}

fn tui_theme() -> &'static TuiTheme {
    static THEME: OnceLock<TuiTheme> = OnceLock::new();
    THEME.get_or_init(|| {
        resolve_tui_theme(
            std::env::var("DEXT_THEME").ok().as_deref(),
            std::env::var("COLORFGBG").ok().as_deref(),
        )
    })
}

fn thinking_bg() -> Color {
    tui_theme().thinking_bg
}

fn steering_bg() -> Color {
    tui_theme().steering_bg
}
const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
const LIVE_BACKEND_RING_CAP: usize = 256_000;
const LIVE_BACKEND_MAX_TOOLS: usize = 8;
const STREAM_BURST_INTERVAL: Duration = Duration::from_millis(24);
const STREAM_BURST_EVENT_CAP: usize = 256;
const STREAM_BURST_BYTE_CAP: usize = 256 * 1024;
const LIVE_OUTPUT_QUEUE_CAP: usize = 256;
const WELCOME_RIGHT_MIN_WIDTH: usize = 80;
const WELCOME_LABEL_GUTTER: usize = 14;
const TIPS: &[&str] = &[
    "Type / to browse commands and their arguments.",
    "Press ? with an empty input to open the complete keymap.",
    "Ctrl+L opens the current read-only todo list.",
    "Ctrl+T shows exact token counts and runtime details.",
    "Ctrl+O expands or collapses the latest tool output.",
    "Ctrl+B opens captured bash output after a command starts.",
    "Shift+Enter or Alt+Enter inserts a newline.",
];

#[derive(Clone, PartialEq, Eq, Hash)]
struct ToolChunk {
    call_tag: String,
    summary: String,
    content: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct InputPreviewSpan {
    start: usize,
    end: usize,
    words: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum PermissionTier {
    Read,
    Write,
    Danger,
}

impl PermissionTier {
    fn from_risk(risk: crate::tool_policy::CommandRisk) -> Self {
        match risk {
            crate::tool_policy::CommandRisk::Read => Self::Read,
            crate::tool_policy::CommandRisk::Write => Self::Write,
            crate::tool_policy::CommandRisk::Danger => Self::Danger,
        }
    }

    fn accent(self) -> Color {
        match self {
            Self::Read => Color::Yellow,
            Self::Write => Color::Yellow,
            Self::Danger => Color::Red,
        }
    }

    fn default_choice(self) -> Choice {
        match self {
            Self::Read | Self::Write => Choice::Once,
            Self::Danger => Choice::Deny,
        }
    }
}

struct PendingPermission {
    tool: String,
    audit_label: String,
    command: String,
    risk: crate::tool_policy::CommandRisk,
    tier: PermissionTier,
    responder: std::sync::mpsc::SyncSender<Choice>,
}

enum LocalAuthResponder {
    Sync(std::sync::mpsc::SyncSender<LocalAuthSecret>),
    Async(tokio::sync::oneshot::Sender<crate::SudoPromptResponse>),
}

impl From<std::sync::mpsc::SyncSender<LocalAuthSecret>> for LocalAuthResponder {
    fn from(sender: std::sync::mpsc::SyncSender<LocalAuthSecret>) -> Self {
        Self::Sync(sender)
    }
}

impl LocalAuthResponder {
    fn send(self, secret: LocalAuthSecret) -> Result<(), LocalAuthSecret> {
        match self {
            Self::Sync(sender) => sender.send(secret).map_err(|error| error.0),
            Self::Async(sender) => {
                sender
                    .send(crate::SudoPromptResponse(secret))
                    .map_err(|mut response| {
                        std::mem::replace(&mut response.0, LocalAuthSecret::Canceled)
                    })
            }
        }
    }
}

struct PendingLocalAuth {
    tool: String,
    message: String,
    responder: LocalAuthResponder,
    request: Option<Arc<()>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WelcomeGit {
    branch: String,
    dirty: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct WelcomeBanner {
    cwd: String,
    model: String,
    approval: String,
    git: Option<WelcomeGit>,
    tip_index: usize,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum Line_ {
    Banner(WelcomeBanner),
    User(String),
    Assistant {
        text: String,
        dim_prefix: bool,
    },
    AnswerPart {
        block_id: u64,
        text: String,
        first: bool,
        last: bool,
        dim_prefix: bool,
        row_start: usize,
        row_end: Option<usize>,
    },
    AnswerGap {
        block_id: u64,
    },
    Tool {
        call_tag: String,
        name: String,
        summary: String,
        ok: Option<bool>,
        content: String,
        group_count: usize,
        group_lines: usize,
        group_chunks: Vec<ToolChunk>,
        duration_secs: u64,
        denied: bool,
        dim: bool,
        density_rank: usize,
        expanded: bool,
    },
    PermissionResult {
        command: String,
        approved: bool,
        always: bool,
    },
    LocalAuth {
        tool: String,
        message: String,
    },
    Info(String),
    Slash(String),
    RuntimeView {
        pack: String,
        title: String,
        markdown: String,
    },
    Warn(String),
    Error(String),
    Retry(String),
    Steering(String),
    SteeringDelivered {
        messages: usize,
        preview: String,
    },
    ThinkingGap {
        block_id: u64,
    },
    ThinkingUnit {
        block_id: u64,
        text: String,
        section_start: bool,
    },
    Blank,
    TurnSep,
}

enum ToTui {
    Event(AgentEvent),
    LiveDelta {
        event: AgentEvent,
        _permit: tokio::sync::OwnedSemaphorePermit,
    },
    PermissionRequest {
        name: String,
        input: Value,
        responder: std::sync::mpsc::SyncSender<Choice>,
    },
    LocalAuthSecretRequest {
        tool: String,
        message: String,
        responder: std::sync::mpsc::SyncSender<LocalAuthSecret>,
    },
    AsyncLocalAuthSecretRequest {
        tool: String,
        message: String,
        responder: tokio::sync::oneshot::Sender<crate::SudoPromptResponse>,
        request: Arc<()>,
    },
    CancelLocalAuth(Arc<()>),
    GitSummary {
        root: PathBuf,
        epoch: u64,
        summary: Option<String>,
    },
    ResumeLoaded {
        root: PathBuf,
        git: Option<String>,
        todos: Vec<TodoItem>,
    },
    ResumeLoadFailed(String),
    RootChanged(PathBuf),
    PathChoices {
        request_id: u64,
        root: PathBuf,
        directory: PathBuf,
        choices: Vec<PathChoice>,
        truncated: bool,
    },
    ResumeChoices {
        request_id: u64,
        result: std::result::Result<ResumePage, String>,
    },
}

enum FromTui {
    Submit {
        text: String,
        pane_width: u16,
    },
    LoginInput(String),
    LoginCancel,
    CycleEffort(i8),
    GitContext {
        root: PathBuf,
        epoch: u64,
        summary: Option<String>,
    },
    ResumeChoices(u64, Arc<std::sync::atomic::AtomicBool>),
    ResumeMore(u64, ResumeDiscovery, Arc<std::sync::atomic::AtomicBool>),
    ResumeSelected(PathBuf),
    Quit,
}

struct TuiSink {
    tx: tokio::sync::mpsc::UnboundedSender<ToTui>,
    live_slots: Arc<tokio::sync::Semaphore>,
}

impl EventSink for TuiSink {
    fn emit(&mut self, event: AgentEvent) {
        crate::record_crash_event(&event);
        let _ = self.tx.send(ToTui::Event(event));
    }
    fn request_permission(&mut self, name: &str, input: &Value) -> Choice {
        let (resp_tx, resp_rx) = std::sync::mpsc::sync_channel(1);
        if self
            .tx
            .send(ToTui::PermissionRequest {
                name: name.to_string(),
                input: input.clone(),
                responder: resp_tx,
            })
            .is_err()
        {
            return Choice::Deny;
        }
        resp_rx.recv().unwrap_or(Choice::Deny)
    }

    fn local_auth_prompt(&mut self, tool: &str, message: &str) {
        let _ = self.tx.send(ToTui::Event(AgentEvent::LocalAuthPrompt {
            tool: tool.to_string(),
            message: message.to_string(),
        }));
    }

    fn live_output_sender(&self) -> Option<crate::LiveOutputSender> {
        let tx = self.tx.clone();
        let slots = self.live_slots.clone();
        Some(Arc::new(move |event| {
            // Use the same ordered queue as tool-start/result and provider
            // output, but keep best-effort backend output bounded.
            if let Ok(permit) = slots.clone().try_acquire_owned() {
                let _ = tx.send(ToTui::LiveDelta {
                    event,
                    _permit: permit,
                });
            }
        }))
    }

    fn request_local_auth_secret_async<'a>(
        &'a mut self,
        tool: &'a str,
        message: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = LocalAuthSecret> + Send + 'a>> {
        Box::pin(async move {
            let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
            let request = Arc::new(());
            if self
                .tx
                .send(ToTui::AsyncLocalAuthSecretRequest {
                    tool: tool.to_string(),
                    message: message.to_string(),
                    responder: resp_tx,
                    request: request.clone(),
                })
                .is_err()
            {
                return LocalAuthSecret::Canceled;
            }
            let _guard = LocalAuthOverlayGuard {
                tx: self.tx.clone(),
                request,
            };
            match resp_rx.await {
                Ok(mut response) => std::mem::replace(&mut response.0, LocalAuthSecret::Canceled),
                Err(_) => LocalAuthSecret::Canceled,
            }
        })
    }

    fn request_local_auth_secret(&mut self, tool: &str, message: &str) -> LocalAuthSecret {
        let (resp_tx, resp_rx) = std::sync::mpsc::sync_channel(0);
        if self
            .tx
            .send(ToTui::LocalAuthSecretRequest {
                tool: tool.to_string(),
                message: message.to_string(),
                responder: resp_tx,
            })
            .is_err()
        {
            return LocalAuthSecret::Unavailable;
        }
        resp_rx.recv().unwrap_or(LocalAuthSecret::Canceled)
    }
}

struct LocalAuthOverlayGuard {
    tx: tokio::sync::mpsc::UnboundedSender<ToTui>,
    request: Arc<()>,
}

impl Drop for LocalAuthOverlayGuard {
    fn drop(&mut self) {
        let _ = self.tx.send(ToTui::CancelLocalAuth(self.request.clone()));
    }
}

#[derive(Clone)]
struct BackendOutput {
    call_id: String,
    call_tag: String,
    name: String,
    summary: String,
    text: String,
    dropped_bytes: usize,
    running: bool,
    partial_stream: Option<String>,
    pending_cr_streams: HashSet<String>,
}

#[derive(Clone)]
struct LiveTool {
    call_id: String,
    call_tag: String,
    name: String,
    summary: String,
    running: bool,
    started: Option<Instant>,
    phase: Option<(String, Instant)>,
}

struct ExpandableBlock {
    name: String,
    expanded: bool,
}

struct ResumeChoice {
    label: String,
    started: String,
    path: PathBuf,
}

struct ResumeRequest(Arc<std::sync::atomic::AtomicBool>);

impl Default for ResumeRequest {
    fn default() -> Self {
        Self(Arc::new(std::sync::atomic::AtomicBool::new(false)))
    }
}

impl Drop for ResumeRequest {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

struct ResumePage {
    choices: Vec<ResumeChoice>,
    remaining: Option<ResumeDiscovery>,
}

struct ResumePicker {
    choices: Vec<ResumeChoice>,
    selected: usize,
    scroll: usize,
    remaining: Option<ResumeDiscovery>,
}

impl ResumePicker {
    fn row_count(&self, loading: bool) -> usize {
        self.choices.len() + usize::from(self.remaining.is_some() || loading)
    }
}

struct PathChoice {
    path: PathBuf,
    directory: bool,
}

struct PathPicker {
    root: PathBuf,
    directory: PathBuf,
    request_id: u64,
    loading: bool,
    scan_started: bool,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    truncated: bool,
    choices: Vec<PathChoice>,
    matches: Vec<usize>,
    match_count: usize,
    query: String,
    selected: usize,
    scroll: usize,
}

fn path_within_picker_root(root: &Path, path: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(root) else {
        return false;
    };
    let mut current = root.to_path_buf();
    for part in relative.components() {
        current.push(part);
        if !current
            .symlink_metadata()
            .is_ok_and(|metadata| !metadata.file_type().is_symlink())
        {
            return false;
        }
    }
    path.canonicalize()
        .is_ok_and(|resolved| resolved.starts_with(root))
}

fn path_query_label(path: &Path) -> Option<Cow<'_, str>> {
    let label = path.to_str()?;
    #[cfg(windows)]
    {
        Some(Cow::Owned(label.replace('\\', "/")))
    }
    #[cfg(not(windows))]
    {
        Some(Cow::Borrowed(label))
    }
}

fn scan_paths(
    root: &Path,
    directory: &Path,
    cancelled: &std::sync::atomic::AtomicBool,
) -> (Vec<PathChoice>, bool) {
    let mut found = Vec::new();
    let mut visited = 0;
    let mut pending = VecDeque::from([(directory.to_path_buf(), 0)]);
    let mut truncated = false;
    while let Some((current, depth)) = pending.pop_front() {
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        if !path_within_picker_root(root, &current) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            if visited >= PATH_SCAN_LIMIT {
                truncated = true;
                break;
            }
            visited += 1;
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() || !(kind.is_dir() || kind.is_file()) {
                continue;
            }
            let path = entry.path();
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.chars().any(|ch| {
                ch.is_control()
                    || is_bidi_format_control(ch)
                    || matches!(ch, '\u{2028}' | '\u{2029}')
            }) || path.as_os_str().len() > 4096
            {
                continue;
            }
            if kind.is_dir()
                && depth < PATH_DEPTH_LIMIT
                && !name.starts_with('.')
                && !matches!(name, "target" | "node_modules" | ".git")
            {
                pending.push_back((path.clone(), depth + 1));
            } else if kind.is_dir() && depth >= PATH_DEPTH_LIMIT {
                truncated = true;
            }
            found.push(PathChoice {
                path,
                directory: kind.is_dir(),
            });
        }
        if truncated && visited >= PATH_SCAN_LIMIT {
            break;
        }
    }
    if !cancelled.load(Ordering::Relaxed) {
        found.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    }
    (found, truncated)
}

impl Drop for PathPicker {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

fn fuzzy_path_score(path: &str, query: &str) -> Option<i64> {
    if query.is_empty() {
        return Some(0);
    }
    let path = path.to_lowercase();
    let query = query.to_lowercase();
    let mut wanted = query.chars();
    let mut next = wanted.next()?;
    let mut score = 0;
    let mut previous = None;
    let mut last_match: Option<usize> = None;
    for (index, ch) in path.chars().enumerate() {
        if ch == next {
            score += 10;
            if previous.is_none_or(|c| matches!(c, '/' | '_' | '-' | '.')) {
                score += 8;
            }
            if last_match.is_some_and(|last| last + 1 == index) {
                score += 5;
            }
            last_match = Some(index);
            if let Some(ch) = wanted.next() {
                next = ch;
            } else {
                return Some(score - index as i64 / 8);
            }
        }
        previous = Some(ch);
    }
    None
}

impl PathPicker {
    fn filter(&mut self) {
        let mut ranked: Vec<_> = self
            .choices
            .iter()
            .enumerate()
            .filter_map(|(index, choice)| {
                let path = choice.path.strip_prefix(&self.directory).ok()?;
                let label = path_query_label(path)?;
                let score = fuzzy_path_score(&label, &self.query)?;
                let top = path.components().next()?.as_os_str().to_string_lossy();
                let generated =
                    top.starts_with('.') || matches!(top.as_ref(), "target" | "node_modules");
                Some((index, score, generated, path.components().count()))
            })
            .collect();
        ranked.sort_unstable_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| (a.2, a.3).cmp(&(b.2, b.3)))
                .then_with(|| self.choices[a.0].path.cmp(&self.choices[b.0].path))
        });
        self.match_count = ranked.len();
        ranked.truncate(PATH_RESULT_LIMIT);
        self.matches = ranked.into_iter().map(|(index, _, _, _)| index).collect();
        self.selected = 0;
        self.scroll = 0;
    }
}

struct SlashCmd {
    name: &'static str,
    args: &'static str,
    help: &'static str,
}

static SLASH_COMMANDS: &[SlashCmd] = &[
    SlashCmd {
        name: "/help",
        args: "",
        help: "show commands",
    },
    SlashCmd {
        name: "/quit",
        args: "",
        help: "exit dext",
    },
    SlashCmd {
        name: "/exit",
        args: "",
        help: "exit dext",
    },
    SlashCmd {
        name: "/reset",
        args: "",
        help: "clear conversation",
    },
    SlashCmd {
        name: "/tools",
        args: "[default|full|status]",
        help: "list/switch tools",
    },
    SlashCmd {
        name: "/history",
        args: "",
        help: "turn count + last 5",
    },
    SlashCmd {
        name: "/system",
        args: "[text]",
        help: "show/replace system prompt",
    },
    SlashCmd {
        name: "/allow",
        args: "<tool>",
        help: "auto-approve native/runtime tool",
    },
    SlashCmd {
        name: "/revoke",
        args: "<tool>",
        help: "remove auto-approval",
    },
    SlashCmd {
        name: "/allowed",
        args: "",
        help: "list native/runtime grants",
    },
    SlashCmd {
        name: "/trust",
        args: "[on|off|status]",
        help: "auto-approve all privileged tools",
    },
    SlashCmd {
        name: "/privacy",
        args: "[on|strict|off|status]",
        help: "control output redaction/path guards",
    },
    SlashCmd {
        name: "/approval",
        args: "[profile]",
        help: "ask|auto-read|auto-write|never|always",
    },
    SlashCmd {
        name: "/preview",
        args: "[off|simple|git]",
        help: "mutation preview mode",
    },
    SlashCmd {
        name: "/sandbox-profile",
        args: "[profile]",
        help: "read-only|workspace-write|danger-full-access",
    },
    SlashCmd {
        name: "/budget",
        args: "[cap|off]",
        help: "show/set spend cap",
    },
    SlashCmd {
        name: "/sandbox",
        args: "[path]",
        help: "show/change sandbox root",
    },
    SlashCmd {
        name: "/model",
        args: "[id]",
        help: "show/change model",
    },
    SlashCmd {
        name: "/providers",
        args: "",
        help: "list providers + auth",
    },
    SlashCmd {
        name: "/provider",
        args: "[id|#]",
        help: "show/switch provider",
    },
    SlashCmd {
        name: "/models",
        args: "[provider|#|all]",
        help: "list active/authenticated models",
    },
    SlashCmd {
        name: "/login",
        args: "[provider|#] [token|web|import]",
        help: "open web login (Enter shows providers)",
    },
    SlashCmd {
        name: "/logout",
        args: "[provider|#]",
        help: "remove stored key",
    },
    SlashCmd {
        name: "/effort",
        args: "[level]",
        help: "off|minimal|low|medium|high|xhigh|max",
    },
    SlashCmd {
        name: "/reasoning-mode",
        args: "[standard|pro|next|prev|status]",
        help: "GPT-5.6 execution mode",
    },
    SlashCmd {
        name: "/context",
        args: "[standard|frugal|status]",
        help: "context and cap mode",
    },
    SlashCmd {
        name: "/tool-profile",
        args: "[lean|full|status]",
        help: "provider tool schema verbosity",
    },
    SlashCmd {
        name: "/compact",
        args: "[status|auto|N%]",
        help: "summarize or set threshold",
    },
    SlashCmd {
        name: "/usage",
        args: "",
        help: "token usage this session",
    },
    SlashCmd {
        name: "/status",
        args: "",
        help: "runtime diagnostics",
    },
    SlashCmd {
        name: "/tokens",
        args: "",
        help: "tokens per message",
    },
    SlashCmd {
        name: "/diagnostics",
        args: "",
        help: "run project diagnostics",
    },
    SlashCmd {
        name: "/save",
        args: "<name>",
        help: "save session as JSONL",
    },
    SlashCmd {
        name: "/export",
        args: "[html|jsonl] [path]",
        help: "export session",
    },
    SlashCmd {
        name: "/resume",
        args: "[name]",
        help: "load session",
    },
    SlashCmd {
        name: "/sessions",
        args: "[list|analyze|brief|grep|failures|verify-log|decisions]",
        help: "inspect saved session history",
    },
    SlashCmd {
        name: "/session",
        args: "[list|analyze|brief|grep|failures|verify-log|decisions]",
        help: "alias for /sessions",
    },
    SlashCmd {
        name: "/pack",
        args: "[list|inspect|run|create]",
        help: "create/discover/invoke shelf packs",
    },
    SlashCmd {
        name: "/shelves",
        args: "",
        help: "list shelf manifests and abilities",
    },
    SlashCmd {
        name: "/project-extensions",
        args: "[status|reset]",
        help: "inspect/reset project extension approval",
    },
    SlashCmd {
        name: "/hooks",
        args: "[reload]",
        help: "show/reload hooks",
    },
    SlashCmd {
        name: "/undo",
        args: "[--diff [id]|--list|--apply|--prune|id]",
        help: "preview or restore a checkpoint; --diff expands the preview",
    },
    SlashCmd {
        name: "/version",
        args: "",
        help: "show version",
    },
];

static TRUST_ARGS: &[&str] = &["on", "off", "status"];
static TOOLS_ARGS: &[&str] = &["default", "full", "status"];
static EFFORT_ARGS: &[&str] = &["off", "minimal", "low", "medium", "high", "xhigh", "max"];
static REASONING_MODE_ARGS: &[&str] = &["standard", "pro", "next", "prev", "status"];
const SLASH_COMPLETION_MAX_VISIBLE: usize = 7;

struct SlashCompletion {
    text: String,
    hint: String,
}

fn provider_arg_completions(cmd: &str, arg_part: &str) -> Vec<SlashCompletion> {
    let Ok(catalog) = load_provider_catalog() else {
        return Vec::new();
    };
    let store = load_auth_store().ok();
    let active = resolve_active_provider_id(&catalog);
    let needle = arg_part.trim().to_ascii_lowercase();

    let mut out = Vec::new();
    for (idx, profile) in catalog.providers.iter().enumerate() {
        let index = (idx + 1).to_string();
        let id = profile.id.to_ascii_lowercase();
        if !needle.is_empty() && !id.starts_with(&needle) && !index.starts_with(&needle) {
            continue;
        }

        let marker = if canonical_provider_id(&profile.id) == canonical_provider_id(&active) {
            "*"
        } else {
            " "
        };

        let hint = if cmd == "login" {
            let auth = store
                .as_ref()
                .map(|s| provider_auth_status(profile, s))
                .unwrap_or_else(|| "unknown".to_string());
            format!(
                "{marker} {} model={} auth={}",
                profile.id, profile.default_model, auth
            )
        } else {
            format!("{marker} {} model={}", profile.id, profile.default_model)
        };

        out.push(SlashCompletion {
            text: format!("/{cmd} {}", profile.id),
            hint: hint.clone(),
        });
        if cmd != "login" {
            out.push(SlashCompletion {
                text: format!("/{cmd} {}", index),
                hint,
            });
        }
    }

    out
}

fn model_arg_completions(arg_part: &str) -> Vec<SlashCompletion> {
    let Ok(catalog) = load_provider_catalog() else {
        return Vec::new();
    };
    let Ok(store) = load_auth_store() else {
        return Vec::new();
    };
    let active = resolve_active_provider_id(&catalog);
    let needle = arg_part.trim().to_ascii_lowercase();
    let has_explicit_provider = arg_part.contains('/') || arg_part.contains(':');
    let mut out = Vec::new();
    let mut seen_texts: HashSet<String> = HashSet::new();
    for profile in &catalog.providers {
        if !provider_has_available_credentials(profile, &store) {
            continue;
        }
        let is_active = canonical_provider_id(&profile.id) == canonical_provider_id(&active);
        for model in curated_provider_models(profile).into_iter() {
            let plain = model.to_ascii_lowercase();
            let qualified = format!("{}/{}", profile.id, model);
            let qualified_colon = format!("{}:{}", profile.id, model);
            if !needle.is_empty()
                && !plain.starts_with(&needle)
                && !qualified.to_ascii_lowercase().starts_with(&needle)
                && !qualified_colon.to_ascii_lowercase().starts_with(&needle)
            {
                continue;
            }
            let hint = format!(
                "{} {} · {} · {}",
                if is_active { "active" } else { "switch" },
                profile.id,
                model,
                provider_auth_status(profile, &store)
            );
            let mut push = |text: String, hint: String, out: &mut Vec<SlashCompletion>| {
                if seen_texts.insert(text.clone()) {
                    out.push(SlashCompletion { text, hint });
                }
            };
            if has_explicit_provider {
                push(format!("/model {qualified}"), hint.clone(), &mut out);
                push(format!("/model {qualified_colon}"), hint, &mut out);
            } else if is_active {
                push(format!("/model {model}"), hint, &mut out);
            } else {
                push(format!("/model {qualified}"), hint, &mut out);
            }
        }
    }
    out
}

fn slash_completions(input: &str) -> Vec<SlashCompletion> {
    let trimmed_start = input.trim_start();
    if !trimmed_start.starts_with('/') {
        return Vec::new();
    }
    let no_prefix = &trimmed_start[1..];
    if no_prefix.is_empty() {
        return SLASH_COMMANDS
            .iter()
            .map(|c| SlashCompletion {
                text: c.name.to_string(),
                hint: if c.args.is_empty() {
                    c.help.to_string()
                } else {
                    format!("{} — {}", c.args, c.help)
                },
            })
            .collect();
    }

    let mut parts = no_prefix.splitn(2, char::is_whitespace);
    let cmd_part = parts.next().unwrap_or("");
    let arg_raw = parts.next().unwrap_or("");
    let arg_part = arg_raw.trim();
    let has_arg_context = no_prefix.chars().any(char::is_whitespace);

    // If there's a space, we're completing arguments for a known command.
    if has_arg_context {
        if matches!(cmd_part, "login" | "provider" | "logout") {
            let provider_comps = provider_arg_completions(cmd_part, arg_part);
            if !provider_comps.is_empty() {
                return provider_comps;
            }
        }
        if cmd_part == "models" {
            let scope = arg_part.to_ascii_lowercase();
            if let Ok(catalog) = load_provider_catalog()
                && let Ok(store) = load_auth_store()
            {
                let active = resolve_active_provider_id(&catalog);
                if arg_part.is_empty() || scope == "all" {
                    let mut out = Vec::new();
                    out.push(SlashCompletion {
                        text: "/models all".to_string(),
                        hint: "list models for all authenticated providers".to_string(),
                    });
                    for profile in &catalog.providers {
                        if !provider_has_available_credentials(profile, &store) {
                            continue;
                        }
                        let marker = if canonical_provider_id(&profile.id)
                            == canonical_provider_id(&active)
                        {
                            "*"
                        } else {
                            " "
                        };
                        out.push(SlashCompletion {
                            text: format!("/models {}", profile.id),
                            hint: format!(
                                "{marker} {} models={} auth={}",
                                profile.id,
                                curated_provider_models(profile).len(),
                                provider_auth_status(profile, &store)
                            ),
                        });
                    }
                    return out;
                }
            }
            let provider_comps = provider_arg_completions(cmd_part, arg_part);
            if !provider_comps.is_empty() {
                return provider_comps;
            }
        }
        if cmd_part == "model" {
            let model_comps = model_arg_completions(arg_part);
            if !model_comps.is_empty() {
                return model_comps;
            }
        }

        let sub_args = match cmd_part {
            "trust" => Some(TRUST_ARGS),
            "tools" => Some(TOOLS_ARGS),
            "effort" => Some(EFFORT_ARGS),
            "reasoning-mode" => Some(REASONING_MODE_ARGS),
            _ => None,
        };
        if let Some(args) = sub_args {
            return args
                .iter()
                .filter(|a| a.starts_with(arg_part) && !a.is_empty())
                .map(|a| SlashCompletion {
                    text: format!("/{} {}", cmd_part, a),
                    hint: String::new(),
                })
                .collect();
        }

        if let Some(cmd) = SLASH_COMMANDS.iter().find(|c| &c.name[1..] == cmd_part)
            && !cmd.args.is_empty()
        {
            return vec![SlashCompletion {
                text: trimmed_start.trim_end().to_string(),
                hint: format!("{} — {}", cmd.args, cmd.help),
            }];
        }
        return Vec::new();
    }

    // Completing the command name itself.
    SLASH_COMMANDS
        .iter()
        .filter(|c| c.name[1..].starts_with(cmd_part))
        .map(|c| SlashCompletion {
            text: c.name.to_string(),
            hint: if c.args.is_empty() {
                c.help.to_string()
            } else {
                format!("{} — {}", c.args, c.help)
            },
        })
        .collect()
}

struct CachedTranscriptRender {
    renders: HashMap<u16, CachedTranscriptVariant>,
}

struct CachedTranscriptVariant {
    text: Text<'static>,
    height: u16,
    weight: usize,
}

struct TranscriptLayoutState {
    transcript_area: Rect,
    input_area: Rect,
    live_indicator_lines: usize,
    live_indicator_top_padding: usize,
    live_indicator_visible: bool,
    live_indicator_scroll_start: usize,
    live_indicator_scroll_end: usize,
    transcript_line_layout: Vec<(usize, usize)>,
    live_indicator_line_layout: Option<(usize, usize)>,
    live_indicator_text: Option<Text<'static>>,
}

#[derive(Clone, Default)]
struct BoundedThinkingLine {
    visible: String,
    bytes: usize,
    chars: usize,
    truncated: bool,
    has_non_whitespace: bool,
    xml_tag: String,
    xml_open_at_end: Option<bool>,
    has_escape: bool,
}

impl BoundedThinkingLine {
    fn push(&mut self, ch: char) {
        self.bytes = self.bytes.saturating_add(ch.len_utf8());
        self.chars = self.chars.saturating_add(1);
        self.has_non_whitespace |= !ch.is_whitespace();
        self.has_escape |= ch == '\u{001b}';
        if (!ch.is_control() || ch == '\t') && !is_bidi_format_control(ch) {
            if !ch.is_whitespace() && self.xml_open_at_end == Some(false) {
                self.xml_open_at_end = None;
            }
            if ch == '<' {
                self.xml_tag.clear();
                self.xml_tag.push(ch);
            } else if !self.xml_tag.is_empty() {
                self.xml_tag.push(ch.to_ascii_lowercase());
                match self.xml_tag.as_str() {
                    "<tool_call" => {
                        self.xml_open_at_end = Some(true);
                        self.xml_tag.clear();
                    }
                    "</tool_call>" => {
                        self.xml_open_at_end = Some(false);
                        self.xml_tag.clear();
                    }
                    tag if "<tool_call".starts_with(tag) || "</tool_call>".starts_with(tag) => {}
                    _ => self.xml_tag.clear(),
                }
            }
        }
        if !self.truncated
            && self.visible.len().saturating_add(ch.len_utf8()) <= THINKING_LINE_DISPLAY_BYTES
        {
            self.visible.push(ch);
        } else if !self.truncated {
            self.visible.clear();
            self.truncated = true;
        }
    }

    fn is_empty(&self) -> bool {
        self.chars == 0
    }

    fn display_text(&self) -> String {
        if self.truncated {
            format!(
                "[long thinking line omitted: {} chars / {} bytes]",
                self.chars, self.bytes
            )
        } else {
            self.visible.clone()
        }
    }
}

#[derive(Clone, Default)]
struct ThinkingLineDecoder {
    line: BoundedThinkingLine,
    pending_cr: bool,
}

impl ThinkingLineDecoder {
    fn push(&mut self, text: &str, mut complete: impl FnMut(BoundedThinkingLine)) {
        for ch in text.chars() {
            if self.pending_cr {
                complete(std::mem::take(&mut self.line));
                self.pending_cr = false;
                if ch == '\n' {
                    continue;
                }
            }
            match ch {
                '\r' => self.pending_cr = true,
                '\n' | '\u{2028}' | '\u{2029}' => {
                    complete(std::mem::take(&mut self.line));
                }
                _ => self.line.push(ch),
            }
        }
    }

    fn finish(&mut self) -> Vec<BoundedThinkingLine> {
        let mut completed = Vec::new();
        if self.pending_cr {
            completed.push(std::mem::take(&mut self.line));
            self.pending_cr = false;
        } else if !self.line.is_empty() {
            completed.push(std::mem::take(&mut self.line));
        }
        completed
    }

    fn open_display_text(&self) -> Option<String> {
        (!self.line.is_empty()).then(|| self.line.display_text())
    }
}

#[derive(Clone, Default)]
struct StreamingPseudoToolFilter {
    redacting_payload: bool,
    redacting_xml: bool,
    redacting_until_blank: bool,
    last_was_marker: bool,
}

impl StreamingPseudoToolFilter {
    fn push_output(&mut self, output: &mut Vec<String>, text: String) {
        if text.is_empty() {
            return;
        }
        self.last_was_marker = text == pseudo_tool_redaction_marker();
        output.push(text);
    }

    fn push_marker(&mut self, output: &mut Vec<String>) {
        if !self.last_was_marker {
            self.push_output(output, pseudo_tool_redaction_marker().to_string());
        }
    }

    fn apply_truncated_boundary(&mut self, line: &BoundedThinkingLine, context_mode: ContextMode) {
        if !line.truncated || !context_mode.is_frugal() {
            return;
        }
        if let Some(open) = line.xml_open_at_end.filter(|_| !line.has_escape) {
            self.redacting_xml = open;
            self.redacting_payload = false;
            self.redacting_until_blank = false;
        } else if !self.redacting_xml {
            self.redacting_until_blank = true;
        }
    }

    fn process_line(&mut self, raw: &str, context_mode: ContextMode) -> Vec<String> {
        let line = sanitize_display_text(raw);
        if !context_mode.is_frugal() {
            let visible = legacy_pseudo_tool_protocol_redact_lines(&line);
            self.last_was_marker = visible == pseudo_tool_redaction_marker();
            return (!visible.is_empty())
                .then_some(visible)
                .into_iter()
                .collect();
        }

        let mut output = Vec::new();
        let lower = line.to_ascii_lowercase();
        let mut remainder = line.as_str();
        loop {
            let lower = &lower[line.len() - remainder.len()..];
            if remainder.trim().is_empty() && !self.redacting_xml {
                self.redacting_payload = false;
                self.redacting_until_blank = false;
                self.last_was_marker = false;
                return output;
            }
            if self.redacting_until_blank {
                return output;
            }
            if self.redacting_xml {
                let Some(end) = lower.find("</tool_call>") else {
                    return output;
                };
                self.redacting_xml = false;
                remainder = remainder[end + "</tool_call>".len()..].trim_start();
                if remainder.is_empty() {
                    return output;
                }
                continue;
            }
            if let Some(start) = lower.find("<tool_call") {
                let prefix = remainder[..start].trim_end();
                self.push_output(&mut output, prefix.to_string());
                self.push_marker(&mut output);
                let xml = &remainder[start..];
                let xml_lower = &lower[start..];
                let Some(end) = xml_lower.find("</tool_call>") else {
                    self.redacting_xml = true;
                    return output;
                };
                remainder = xml[end + "</tool_call>".len()..].trim_start();
                if remainder.is_empty() {
                    return output;
                }
                continue;
            }
            if self.redacting_payload {
                if text_line_looks_like_pseudo_tool_payload(remainder) {
                    return output;
                }
                self.redacting_payload = false;
            }
            if text_line_looks_like_pseudo_tool_syntax(remainder)
                || text_line_looks_like_pseudo_tool_start(remainder)
            {
                self.push_marker(&mut output);
                self.redacting_payload = pseudo_tool_line_opens_payload_block(remainder);
            } else {
                self.push_output(&mut output, remainder.to_string());
            }
            return output;
        }
    }
}

fn thinking_line_boundaries(raw: &str) -> impl Iterator<Item = usize> + '_ {
    let mut chars = raw.char_indices().peekable();
    let mut last = 0;
    std::iter::from_fn(move || {
        while let Some((offset, ch)) = chars.next() {
            if matches!(ch, '\r' | '\n' | '\u{2028}' | '\u{2029}') {
                last = offset + ch.len_utf8();
                if ch == '\r' && chars.peek().is_some_and(|(_, next)| *next == '\n') {
                    last = chars.next().unwrap().0 + 1;
                }
                return Some(last);
            }
        }
        if last < raw.len() {
            last = raw.len();
            Some(last)
        } else {
            None
        }
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ThinkingDisplayUnit {
    text: String,
    section_start: bool,
}

#[derive(Clone)]
struct ThinkingBoundary {
    answer_id: u64,
    raw_bytes: usize,
    lines: usize,
    end: usize,
}

struct ThinkingHandoff {
    units: Vec<ThinkingDisplayUnit>,
    boundaries: Vec<ThinkingBoundary>,
}

struct ActiveThinking {
    block_id: u64,
    context_mode: ContextMode,
    decoder: ThinkingLineDecoder,
    filter: StreamingPseudoToolFilter,
    section_has_content: bool,
    completed_lines: usize,
    units: Vec<ThinkingDisplayUnit>,
    queued_units: usize,
    display_exhausted: bool,
    committed: bool,
    deferred_source: Option<String>,
    handoff: Option<ThinkingHandoff>,
}

impl ActiveThinking {
    fn new(block_id: u64, context_mode: ContextMode) -> Self {
        Self {
            block_id,
            context_mode,
            decoder: ThinkingLineDecoder::default(),
            filter: StreamingPseudoToolFilter::default(),
            section_has_content: false,
            completed_lines: 0,
            units: Vec::new(),
            queued_units: 0,
            display_exhausted: false,
            committed: false,
            deferred_source: None,
            handoff: None,
        }
    }

    fn push_unit(&mut self, text: String, section_start: bool) {
        if self.display_exhausted || text.trim().is_empty() {
            return;
        }
        if self.units.len() < THINKING_UNIT_DISPLAY_CAP {
            self.units.push(ThinkingDisplayUnit {
                text,
                section_start,
            });
        } else {
            self.units.push(ThinkingDisplayUnit {
                text: THINKING_UNITS_OMITTED.to_string(),
                section_start,
            });
            self.display_exhausted = true;
        }
    }

    fn process_completed_line(&mut self, line: BoundedThinkingLine) {
        self.completed_lines = self.completed_lines.saturating_add(1);
        if !line.has_non_whitespace {
            let _ = self.filter.process_line("", self.context_mode);
            if !self.filter.redacting_xml {
                self.section_has_content = false;
            }
            return;
        }

        let section_start = !self.section_has_content;
        let display_text = line.display_text();
        let sanitized_empty = sanitize_display_text(&display_text).trim().is_empty();
        let visible = self.filter.process_line(&display_text, self.context_mode);
        let emitted = !visible.is_empty();
        for (index, text) in visible.into_iter().enumerate() {
            self.push_unit(text, section_start && index == 0);
        }
        self.filter
            .apply_truncated_boundary(&line, self.context_mode);
        if emitted {
            self.section_has_content = true;
        } else if sanitized_empty
            && !self.filter.redacting_payload
            && !self.filter.redacting_xml
            && !self.filter.redacting_until_blank
        {
            self.section_has_content = false;
        }
    }

    fn push(&mut self, text: &str) {
        let mut decoder = std::mem::take(&mut self.decoder);
        decoder.push(text, |line| self.process_completed_line(line));
        self.decoder = decoder;
    }

    fn finish(&mut self) {
        for line in self.decoder.finish() {
            self.process_completed_line(line);
        }
    }

    fn finished_tail(&self) -> Vec<ThinkingDisplayUnit> {
        if self.display_exhausted {
            return Vec::new();
        }
        let mut tail = Self::new(self.block_id, self.context_mode);
        tail.decoder = self.decoder.clone();
        tail.filter = self.filter.clone();
        tail.section_has_content = self.section_has_content;
        tail.finish();
        let remaining = THINKING_UNIT_DISPLAY_CAP.saturating_sub(self.units.len());
        tail.units.truncate(remaining + 1);
        if tail.units.len() > remaining {
            tail.units[remaining].text = THINKING_UNITS_OMITTED.to_string();
        }
        tail.units
    }

    fn open_units(&self) -> Vec<ThinkingDisplayUnit> {
        if self.display_exhausted || !self.decoder.line.has_non_whitespace {
            return Vec::new();
        }
        let Some(open) = self.decoder.open_display_text() else {
            return Vec::new();
        };
        let mut preview = self.filter.clone();
        let section_start = !self.section_has_content;
        let visible = preview.process_line(&open, self.context_mode);
        let remaining = THINKING_UNIT_DISPLAY_CAP.saturating_sub(self.units.len());
        visible
            .into_iter()
            .filter(|text| !text.trim().is_empty())
            .take(remaining + 1)
            .enumerate()
            .map(|(index, text)| ThinkingDisplayUnit {
                text: if index == remaining {
                    THINKING_UNITS_OMITTED.to_string()
                } else {
                    text
                },
                section_start: section_start && index == 0,
            })
            .collect()
    }
}

struct ActiveAnswer {
    block_id: u64,
    sealed_bytes: usize,
    dim_prefix: bool,
    started: bool,
    scan_at: usize,
    scan_step: usize,
    exhausted: bool,
    visible: String,
    completed_visible_bytes: usize,
    completed_lines: usize,
    decoder: ThinkingLineDecoder,
    filter: StreamingPseudoToolFilter,
    progressive_rows: Vec<Line<'static>>,
    render_width: u16,
    progressive_version: Option<(usize, usize, u16)>,
    live_cache: std::cell::RefCell<Option<(u16, Vec<Line<'static>>)>>,
}

const ANSWER_DISPLAY_CAP: usize = 4 * 1024 * 1024;
const ANSWER_SCAN_STEP: usize = 512;
const ANSWER_LINE_LIMIT: usize = 4096;
const ANSWER_ROW_LIMIT: usize = 4096;
const ANSWER_DISPLAY_OMITTED: &str = "\n\n[answer display limit reached]";

fn bounded_answer_text(source: &str, context_mode: ContextMode) -> String {
    let mut end = source.len().min(ANSWER_DISPLAY_CAP);
    while !source.is_char_boundary(end) {
        end -= 1;
    }
    let mut truncated = false;
    let mut decoder = ThinkingLineDecoder::default();
    let mut filter = StreamingPseudoToolFilter::default();
    let mut result = String::new();
    let mut lines = 0;
    decoder.push(&source[..end], |line| {
        if truncated {
            return;
        }
        if lines == ANSWER_LINE_LIMIT {
            truncated = true;
            return;
        }
        lines += 1;
        truncated = !append_answer_line(&mut result, &mut filter, &line, context_mode, true);
    });
    for line in decoder.finish() {
        if truncated || lines == ANSWER_LINE_LIMIT {
            truncated = true;
            break;
        }
        truncated = !append_answer_line(
            &mut result,
            &mut filter,
            &line,
            context_mode,
            source[..end].ends_with('\r'),
        );
    }
    if truncated || end < source.len() {
        result.push_str(ANSWER_DISPLAY_OMITTED);
    }
    result
}

fn append_answer_line(
    visible: &mut String,
    filter: &mut StreamingPseudoToolFilter,
    line: &BoundedThinkingLine,
    context_mode: ContextMode,
    terminated: bool,
) -> bool {
    let display = if line.truncated {
        "[long answer line omitted]".to_string()
    } else {
        line.display_text()
    };
    let output = filter.process_line(&display, context_mode);
    let mut fits = true;
    if !line.has_non_whitespace && !filter.redacting_xml {
        fits = append_answer_display(visible, if terminated { "\n" } else { "" });
    } else {
        let count = output.len();
        for (index, text) in output.into_iter().enumerate() {
            fits = append_answer_display(visible, &text)
                && (!(terminated || index + 1 < count) || append_answer_display(visible, "\n"));
            if !fits {
                break;
            }
        }
    }
    filter.apply_truncated_boundary(line, context_mode);
    fits
}

fn append_answer_display(target: &mut String, text: &str) -> bool {
    let remaining = ANSWER_DISPLAY_CAP.saturating_sub(target.len());
    let mut end = text.len().min(remaining);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    target.push_str(&text[..end]);
    end == text.len()
}

fn answer_block_end(source: &str, end: usize) -> usize {
    let content_end = source[..end]
        .trim_end_matches([' ', '\t', '\r', '\n'])
        .len();
    source[content_end..end]
        .find('\n')
        .map_or(end, |offset| content_end + offset + 1)
}

fn answer_stable_end(source: &str) -> usize {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut stable = 0usize;
    let mut previous_end = 0usize;
    let mut top_tag = None;
    for (event, range) in Parser::new_ext(source, Options::ENABLE_TABLES).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                if depth == 0 {
                    if previous_end > 0 {
                        stable = previous_end;
                    }
                    start = range.start;
                    top_tag = Some(tag.clone());
                }
                depth += 1;
            }
            Event::End(tag) => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    previous_end = answer_block_end(source, range.end);
                    let terminated = match (&top_tag, tag) {
                        (Some(Tag::CodeBlock(_)), TagEnd::CodeBlock) => {
                            if !source[..range.end].ends_with('\n')
                                && !source[range.end..].starts_with('\n')
                            {
                                continue;
                            }
                            let lines = source[start..range.end].lines().collect::<Vec<_>>();
                            lines
                                .first()
                                .and_then(|line| fence_delimiter(line))
                                .is_some_and(|delimiter| {
                                    find_fence_close(&lines, 0, delimiter).is_some()
                                })
                        }
                        (_, TagEnd::Paragraph) => {
                            source[range.end..].starts_with('\n')
                                && source[..range.end].ends_with('\n')
                        }
                        (_, TagEnd::Heading(_)) => source[..range.end].ends_with('\n'),
                        _ => false,
                    };
                    if terminated {
                        stable = previous_end;
                    }
                }
            }
            Event::Rule if depth == 0 => {
                if source[..range.end].ends_with('\n') {
                    stable = range.end;
                }
                previous_end = range.end;
            }
            _ => {}
        }
    }
    stable
}

struct TuiState {
    pending_insert: Vec<Line_>,
    prepared_insert_retry: Vec<Line_>,
    transcript: Vec<Line_>,
    render_cache: HashMap<u64, CachedTranscriptRender>,
    render_cache_weight: usize,
    transcript_rendered_width: u16,
    transcript_hover_expandable: Option<usize>,
    transcript_area: Rect,
    input_area: Rect,
    inspector_area: Rect,
    live_indicator_height: u16,
    live_indicator_visible: bool,
    live_indicator_text: Option<Text<'static>>,
    live_indicator_lines: usize,
    live_indicator_top_padding: usize,
    live_indicator_scroll_start: usize,
    live_indicator_scroll_end: usize,
    transcript_line_layout: Vec<(usize, usize)>,
    live_indicator_line_layout: Option<(usize, usize)>,
    live_tools: Vec<LiveTool>,
    input: String,
    cursor: usize,
    login_input: String,
    login_cursor: usize,
    input_preview_spans: Vec<InputPreviewSpan>,
    history: VecDeque<String>,
    history_idx: Option<usize>,
    status: String,
    usage: Usage,
    // Tokens the most recent request actually carried (live request-level context).
    // Distinct from `usage` which is cumulative session billing.
    last_turn_context_tokens: u64,
    history_chars: u64,
    model: String,
    context_window_tokens: u64,
    sandbox: String,
    sandbox_path: PathBuf,
    git_epoch: u64,
    streaming_text: String,
    active_answer: Option<ActiveAnswer>,
    provisional_answers: Vec<u64>,
    provisional_answer_chars: u64,
    next_answer_block_id: u64,
    canonical_answers: HashMap<u64, (String, bool)>,
    streaming_thinking: String,
    active_thinking: Option<ActiveThinking>,
    provisional_thinking: Vec<ActiveThinking>,
    next_thinking_block_id: u64,
    thinking_reconcile_mismatches: u64,
    visual_transaction_pending: bool,
    stream_started_at: Option<Instant>,
    agent_active_elapsed: Duration,
    agent_active_started_at: Option<Instant>,
    stream_chars: u64,
    pending_perm: Option<PendingPermission>,
    pending_local_auth: Option<PendingLocalAuth>,
    pending_login_provider: Option<String>,
    local_auth_input: String,
    // Secret-looking input the user was warned about; sending requires an
    // identical second Enter so credentials never reach the model by accident.
    pending_secret_send: Option<String>,
    agent_busy: bool,
    quit: bool,
    frame_count: u64,
    approval_profile: ApprovalProfile,
    thinking_effort: ThinkingEffort,
    reasoning_mode: ReasoningMode,
    last_expandable: Option<ExpandableBlock>,
    show_help: bool,
    help_scroll: usize,
    resume_request: Option<ResumeRequest>,
    resume_loading: bool,
    resume_request_id: u64,
    resume_picker: Option<ResumePicker>,
    path_picker: Option<PathPicker>,
    path_request_id: u64,
    show_todos: bool,
    todo_items: Vec<TodoItem>,
    todo_scroll: usize,
    show_status_details: bool,
    show_inspector: bool,
    slash_acomp_sel: Option<usize>,
    slash_acomp_scroll: usize,
    git_branch: Option<String>,
    git_branch_refreshed: Option<Instant>,
    git_refresh_in_flight: bool,
    tool_tint_parity: bool,
    transcript_needs_rebuild: bool,
    call_tag_seq: usize,
    turn_seq: usize,
    call_tags: HashMap<String, String>,
    verbose: bool,
    input_display_override: Option<String>,
    external_telemetry: ExternalTelemetry,
    retry_status: Option<String>,
    compacting: bool,
    background_compaction: Option<(String, String)>,
    compacting_resume_busy: bool,
    provider_label: String,
    api_family: String,
    auth_source: String,
    context_mode: ContextMode,
    last_retry_reason: Option<String>,
    workaround_fired: bool,
    assistant_prefix_seen: bool,
    turn_tool_counts: HashMap<String, usize>,
    turn_error_count: usize,
    turn_start_at: Option<Instant>,
    todo_progress: Option<TodoProgress>,
    debug_events: VecDeque<String>,
    backend_outputs: VecDeque<BackendOutput>,
    backend_viewer_open: bool,
    backend_viewer_call_id: Option<String>,
    backend_viewer_scroll_from_bottom: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TodoProgress {
    total: usize,
    completed: usize,
    in_progress: usize,
    active: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TodoItemStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TodoItem {
    text: String,
    status: TodoItemStatus,
}

impl TuiState {
    fn start_resume_request(&mut self) -> (u64, Arc<std::sync::atomic::AtomicBool>) {
        self.resume_request_id = self.resume_request_id.wrapping_add(1);
        let request = ResumeRequest::default();
        let cancelled = Arc::clone(&request.0);
        self.resume_request = Some(request);
        (self.resume_request_id, cancelled)
    }

    fn close_resume_picker(&mut self) {
        self.resume_request = None;
        self.resume_picker = None;
    }

    fn new(
        model: String,
        context_window_tokens: u64,
        sandbox: String,
        approval_profile: ApprovalProfile,
        thinking_effort: ThinkingEffort,
    ) -> Self {
        Self {
            pending_insert: Vec::new(),
            prepared_insert_retry: Vec::new(),
            transcript: Vec::new(),
            render_cache: HashMap::new(),
            render_cache_weight: 0,
            transcript_rendered_width: 0,
            transcript_hover_expandable: None,
            transcript_area: Rect::default(),
            input_area: Rect::default(),
            inspector_area: Rect::default(),
            live_indicator_height: 0,
            live_indicator_visible: false,
            live_indicator_text: None,
            live_indicator_lines: 0,
            live_indicator_top_padding: 0,
            live_indicator_scroll_start: 0,
            live_indicator_scroll_end: 0,
            transcript_line_layout: Vec::new(),
            live_indicator_line_layout: None,
            live_tools: Vec::new(),
            input: String::new(),
            cursor: 0,
            login_input: String::new(),
            login_cursor: 0,
            input_preview_spans: Vec::new(),
            history: VecDeque::new(),
            history_idx: None,
            status: "ready".into(),
            usage: Usage::default(),
            last_turn_context_tokens: 0,
            history_chars: 0,
            model,
            context_window_tokens,
            sandbox_path: PathBuf::from(&sandbox),
            git_epoch: 0,
            sandbox,
            streaming_text: String::new(),
            active_answer: None,
            provisional_answers: Vec::new(),
            provisional_answer_chars: 0,
            next_answer_block_id: 1,
            canonical_answers: HashMap::new(),
            streaming_thinking: String::new(),
            active_thinking: None,
            provisional_thinking: Vec::new(),
            next_thinking_block_id: 1,
            thinking_reconcile_mismatches: 0,
            visual_transaction_pending: false,
            stream_started_at: None,
            agent_active_elapsed: Duration::ZERO,
            agent_active_started_at: None,
            stream_chars: 0,
            pending_perm: None,
            pending_local_auth: None,
            pending_login_provider: None,
            local_auth_input: String::new(),
            pending_secret_send: None,
            agent_busy: false,
            quit: false,
            frame_count: 0,
            approval_profile,
            thinking_effort,
            reasoning_mode: ReasoningMode::default(),
            context_mode: ContextMode::Standard,
            last_expandable: None,
            show_help: false,
            help_scroll: 0,
            resume_request: None,
            resume_loading: false,
            resume_request_id: 0,
            resume_picker: None,
            path_picker: None,
            path_request_id: 0,
            show_todos: false,
            todo_items: Vec::new(),
            todo_scroll: 0,
            show_status_details: false,
            show_inspector: false,
            slash_acomp_sel: None,
            slash_acomp_scroll: 0,
            git_branch: None,
            git_branch_refreshed: None,
            git_refresh_in_flight: false,
            tool_tint_parity: false,
            transcript_needs_rebuild: false,
            call_tag_seq: 0,
            turn_seq: 0,
            call_tags: HashMap::new(),
            verbose: true,
            input_display_override: None,
            external_telemetry: ExternalTelemetry::default(),
            retry_status: None,
            compacting: false,
            background_compaction: None,
            compacting_resume_busy: false,
            provider_label: String::new(),
            api_family: String::new(),
            auth_source: String::new(),
            last_retry_reason: None,
            workaround_fired: false,
            assistant_prefix_seen: false,
            turn_tool_counts: HashMap::new(),
            turn_error_count: 0,
            turn_start_at: None,
            todo_progress: None,
            debug_events: VecDeque::new(),
            backend_outputs: VecDeque::new(),
            backend_viewer_open: false,
            backend_viewer_call_id: None,
            backend_viewer_scroll_from_bottom: 0,
        }
    }

    fn set_agent_busy_at(&mut self, busy: bool, now: Instant) {
        if busy {
            if self.agent_active_started_at.is_none() {
                self.agent_active_started_at = Some(now);
            }
        } else if let Some(started_at) = self.agent_active_started_at.take() {
            self.agent_active_elapsed = self
                .agent_active_elapsed
                .saturating_add(now.saturating_duration_since(started_at));
        }
        self.agent_busy = busy;
    }

    fn set_agent_busy(&mut self, busy: bool) {
        self.set_agent_busy_at(busy, Instant::now());
    }

    fn set_todo_items(&mut self, items: Vec<TodoItem>) {
        self.todo_progress = todo_progress_from_items(&items);
        self.todo_items = items;
        self.todo_scroll = 0;
    }

    fn toggle_todo_view(&mut self) {
        self.show_todos = !self.show_todos;
        self.todo_scroll = 0;
        self.show_help = false;
        self.status = if self.show_todos {
            "todo list visible".to_string()
        } else {
            "todo list hidden".to_string()
        };
    }

    fn scroll_todo_view(&mut self, delta: isize) {
        if delta >= 0 {
            self.todo_scroll = self.todo_scroll.saturating_add(delta as usize);
        } else {
            self.todo_scroll = self.todo_scroll.saturating_sub(delta.unsigned_abs());
        }
    }

    fn begin_git_branch_refresh(&mut self) -> bool {
        let stale = self
            .git_branch_refreshed
            .is_none_or(|refreshed| refreshed.elapsed() >= Duration::from_secs(2));
        if self.git_refresh_in_flight || !stale {
            return false;
        }
        self.git_refresh_in_flight = true;
        true
    }

    fn apply_git_branch_refresh(&mut self, summary: Option<String>) {
        self.git_branch = summary;
        self.git_branch_refreshed = Some(Instant::now());
        self.git_refresh_in_flight = false;
    }

    fn push_debug_event(&mut self, event: impl Into<String>) {
        const MAX_DEBUG_EVENTS: usize = 80;
        self.debug_events.push_back(event.into());
        while self.debug_events.len() > MAX_DEBUG_EVENTS {
            self.debug_events.pop_front();
        }
    }

    fn selected_backend_index(&self) -> Option<usize> {
        if let Some(call_id) = self.backend_viewer_call_id.as_deref()
            && let Some(idx) = self
                .backend_outputs
                .iter()
                .position(|output| output.call_id == call_id)
        {
            return Some(idx);
        }
        self.backend_outputs.len().checked_sub(1)
    }

    fn selected_backend_output(&self) -> Option<&BackendOutput> {
        self.selected_backend_index()
            .and_then(|idx| self.backend_outputs.get(idx))
    }

    fn set_backend_selection_to_latest(&mut self) {
        self.backend_viewer_call_id = self
            .backend_outputs
            .back()
            .map(|output| output.call_id.clone());
        self.backend_viewer_scroll_from_bottom = 0;
    }

    fn open_backend_viewer(&mut self) -> bool {
        if self.backend_outputs.is_empty() {
            self.status = "backend output unavailable".to_string();
            return false;
        }
        self.backend_viewer_open = true;
        if self.backend_viewer_call_id.as_ref().is_none_or(|call_id| {
            !self
                .backend_outputs
                .iter()
                .any(|output| &output.call_id == call_id)
        }) {
            self.set_backend_selection_to_latest();
        }
        self.status = "backend viewer open".to_string();
        true
    }

    fn close_backend_viewer(&mut self) {
        let was_open = self.backend_viewer_open;
        self.backend_viewer_open = false;
        if was_open {
            self.status = "backend viewer closed".to_string();
        }
    }

    fn cycle_backend_selection(&mut self, delta: isize) {
        if self.backend_outputs.is_empty() {
            self.backend_viewer_call_id = None;
            self.backend_viewer_scroll_from_bottom = 0;
            return;
        }
        let len = self.backend_outputs.len();
        let current = self
            .selected_backend_index()
            .unwrap_or(len.saturating_sub(1));
        let next = ((current as isize + delta).rem_euclid(len as isize)) as usize;
        self.backend_viewer_call_id = self
            .backend_outputs
            .get(next)
            .map(|output| output.call_id.clone());
        self.backend_viewer_scroll_from_bottom = 0;
    }

    fn append_backend_output_text(output: &mut BackendOutput, text: String) {
        output.text.push_str(&text);
        if output.text.len() <= LIVE_BACKEND_RING_CAP {
            return;
        }
        let mut drain_to = output.text.len() - LIVE_BACKEND_RING_CAP;
        while drain_to < output.text.len() && !output.text.is_char_boundary(drain_to) {
            drain_to += 1;
        }
        output.text.drain(..drain_to);
        output.dropped_bytes = output.dropped_bytes.saturating_add(drain_to);
    }

    fn normalize_backend_newlines(text: &str, suppress_leading_lf: bool) -> (String, bool) {
        let mut out = String::with_capacity(text.len());
        let mut chars = text.chars().peekable();
        if suppress_leading_lf && chars.peek() == Some(&'\n') {
            chars.next();
        }
        let mut trailing_cr = false;
        while let Some(ch) = chars.next() {
            if ch == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                } else if chars.peek().is_none() {
                    trailing_cr = true;
                }
                out.push('\n');
            } else {
                out.push(ch);
            }
        }
        (out, trailing_cr)
    }

    fn append_backend_labeled_text(output: &mut BackendOutput, stream: &str, text: &str) {
        if text.is_empty() {
            return;
        }
        let label = if stream == "stderr" {
            "stderr"
        } else {
            "stdout"
        };
        let suppress_leading_lf = output.pending_cr_streams.remove(label);
        let (normalized, trailing_cr) = Self::normalize_backend_newlines(text, suppress_leading_lf);
        if trailing_cr {
            output.pending_cr_streams.insert(label.to_string());
        }
        if normalized.is_empty() {
            return;
        }
        let mut line_open_stream = if output.text.ends_with('\n') {
            None
        } else {
            output.partial_stream.clone()
        };
        let mut ends_with_newline = output.text.is_empty() || output.text.ends_with('\n');
        let mut chunk = String::new();

        for piece in normalized.split_inclusive('\n') {
            if piece.is_empty() {
                continue;
            }
            let continues_same_line =
                line_open_stream.as_deref() == Some(label) && !ends_with_newline;
            if !continues_same_line {
                if !ends_with_newline {
                    chunk.push('\n');
                }
                chunk.push_str(label);
                chunk.push_str(" │ ");
            }
            chunk.push_str(piece);
            if piece.ends_with('\n') {
                line_open_stream = None;
                ends_with_newline = true;
            } else {
                line_open_stream = Some(label.to_string());
                ends_with_newline = false;
            }
        }

        output.partial_stream = if ends_with_newline {
            None
        } else {
            line_open_stream
        };
        Self::append_backend_output_text(output, chunk);
    }

    fn trim_backend_outputs(&mut self) {
        while self.backend_outputs.len() > LIVE_BACKEND_MAX_TOOLS {
            let removed_selected = self
                .backend_outputs
                .front()
                .zip(self.backend_viewer_call_id.as_ref())
                .is_some_and(|(output, selected)| output.call_id == *selected);
            self.backend_outputs.pop_front();
            if removed_selected {
                self.set_backend_selection_to_latest();
            }
        }
    }

    fn upsert_backend_output(
        &mut self,
        call_id: &str,
        name: &str,
        summary: &str,
        running: bool,
        create: bool,
    ) {
        if name != "bash" {
            return;
        }
        let call_tag = self.tool_tag_for(call_id);
        if let Some(output) = self
            .backend_outputs
            .iter_mut()
            .find(|output| output.call_id == call_id)
        {
            output.call_tag = call_tag;
            output.name = name.to_string();
            if !summary.is_empty() {
                output.summary = summary.to_string();
            }
            output.running = running;
        } else if create {
            self.backend_outputs.push_back(BackendOutput {
                call_id: call_id.to_string(),
                call_tag,
                name: name.to_string(),
                summary: summary.to_string(),
                text: String::new(),
                dropped_bytes: 0,
                running,
                partial_stream: None,
                pending_cr_streams: HashSet::new(),
            });
            if self.backend_viewer_call_id.is_none() {
                self.set_backend_selection_to_latest();
            }
        }
        self.trim_backend_outputs();
    }

    fn apply_backend_output_delta(
        &mut self,
        call_id: String,
        name: String,
        stream: String,
        text: String,
    ) {
        if !self
            .backend_outputs
            .iter()
            .any(|output| output.call_id == call_id)
        {
            self.upsert_backend_output(&call_id, &name, "", true, true);
        }
        if let Some(output) = self
            .backend_outputs
            .iter_mut()
            .find(|output| output.call_id == call_id)
        {
            Self::append_backend_labeled_text(output, &stream, &text);
        }
    }

    fn backend_body_rows_for_width(&self, width: u16) -> Vec<String> {
        let Some(output) = self.selected_backend_output() else {
            return vec!["No backend output captured yet.".to_string()];
        };
        let inner = width.max(1) as usize;
        let mut rows = Vec::new();
        if output.dropped_bytes > 0 {
            rows.push(clamp_chars(
                &format!(
                    "…[dropped oldest {} bytes from live ring buffer]",
                    output.dropped_bytes
                ),
                inner,
            ));
        }
        if output.text.is_empty() {
            rows.push("(waiting for bash output…)".to_string());
        } else {
            for line in sanitize_display_text(&output.text).lines() {
                rows.extend(wrap_plain_visual(line, inner));
            }
        }
        rows
    }

    fn clamp_backend_scroll(&mut self, body_rows: usize, visible_rows: usize) {
        let max_scroll = body_rows.saturating_sub(visible_rows);
        self.backend_viewer_scroll_from_bottom =
            self.backend_viewer_scroll_from_bottom.min(max_scroll);
    }

    fn scroll_backend_viewer(&mut self, delta_from_bottom: isize) {
        if delta_from_bottom >= 0 {
            self.backend_viewer_scroll_from_bottom = self
                .backend_viewer_scroll_from_bottom
                .saturating_add(delta_from_bottom as usize);
        } else {
            self.backend_viewer_scroll_from_bottom = self
                .backend_viewer_scroll_from_bottom
                .saturating_sub(delta_from_bottom.unsigned_abs());
        }
    }

    fn last_history_line(&self) -> Option<&Line_> {
        self.pending_insert
            .last()
            .or_else(|| self.prepared_insert_retry.last())
            .or_else(|| self.transcript.last())
    }

    // Provisional blocks own adjacent gaps so rollback cannot leave stray spacing.
    fn history_separator(last: &Line_, next: &Line_) -> Line_ {
        if let Some(block_id) = Self::answer_block_id(next).or_else(|| Self::answer_block_id(last))
        {
            return Line_::AnswerGap { block_id };
        }
        Self::thinking_block_id(next)
            .or_else(|| Self::thinking_block_id(last))
            .map_or(Line_::Blank, |block_id| Line_::ThinkingGap { block_id })
    }

    fn queue(&mut self, line: Line_) {
        let needs_trailing_blank =
            matches!(line, Line_::PermissionResult { .. } | Line_::Steering(_));
        if let Some(separator) = self
            .last_history_line()
            .filter(|last| Self::spacing_needed_between(last, &line))
            .map(|last| Self::history_separator(last, &line))
        {
            self.pending_insert.push(separator);
        }
        self.pending_insert.push(line);
        if needs_trailing_blank {
            self.pending_insert.push(Line_::Blank);
        }
    }

    fn answer_block_id(line: &Line_) -> Option<u64> {
        match line {
            Line_::AnswerPart { block_id, .. } | Line_::AnswerGap { block_id } => Some(*block_id),
            _ => None,
        }
    }

    fn rollback_answer_blocks(&mut self, discarded: &HashSet<u64>) {
        self.canonical_answers
            .retain(|id, _| !discarded.contains(id));
        let mut removed = false;
        for (index, items) in [
            &mut self.transcript,
            &mut self.prepared_insert_retry,
            &mut self.pending_insert,
        ]
        .into_iter()
        .enumerate()
        {
            let before = items.len();
            items.retain(|line| {
                Self::answer_block_id(line).is_none_or(|id| !discarded.contains(&id))
            });
            removed |= before != items.len();
            if before != items.len() && index < 2 {
                self.transcript_needs_rebuild = true;
            }
        }
        if removed {
            self.repair_history_spacing();
            self.visual_transaction_pending = true;
        }
    }

    fn commit_answer_preview(&mut self) {
        self.provisional_answers.clear();
        self.provisional_answer_chars = 0;
    }

    fn discard_answer_preview(&mut self) {
        let discarded = self
            .provisional_answers
            .drain(..)
            .chain(self.active_answer.take().map(|answer| answer.block_id))
            .collect();
        self.rollback_answer_blocks(&discarded);
        self.streaming_text.clear();
        self.stream_started_at = None;
        self.flush_deferred_thinking();
    }

    fn sync_answer_visibility(&mut self) {
        let Some(previous) = self.active_answer.take() else {
            return;
        };
        let exhausted = previous.exhausted;
        self.rollback_answer_blocks(&HashSet::from([previous.block_id]));
        let raw = std::mem::take(&mut self.streaming_text);
        let mut active = self.start_answer();
        active.block_id = previous.block_id;
        active.dim_prefix = previous.dim_prefix;
        self.active_answer = Some(active);
        self.push_answer_delta(&raw);
        if exhausted
            && let Some(active) = self.active_answer.as_mut()
            && !active.exhausted
        {
            active.exhausted = true;
            active.visible.push_str(ANSWER_DISPLAY_OMITTED);
            active.live_cache.get_mut().take();
        }
    }

    fn start_answer(&mut self) -> ActiveAnswer {
        let block_id = self.next_answer_block_id;
        self.next_answer_block_id = self.next_answer_block_id.wrapping_add(1).max(1);
        ActiveAnswer {
            block_id,
            sealed_bytes: 0,
            dim_prefix: self.assistant_prefix_seen,
            started: false,
            scan_at: 0,
            scan_step: ANSWER_SCAN_STEP,
            exhausted: false,
            visible: String::new(),
            completed_visible_bytes: 0,
            completed_lines: 0,
            decoder: ThinkingLineDecoder::default(),
            filter: StreamingPseudoToolFilter::default(),
            progressive_rows: Vec::new(),
            render_width: self.transcript_rendered_width,
            progressive_version: None,
            live_cache: std::cell::RefCell::new(None),
        }
    }

    fn push_answer_delta(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let new_answer = self.active_answer.is_none();
        let mut active = self
            .active_answer
            .take()
            .unwrap_or_else(|| self.start_answer());
        if new_answer {
            self.handoff_thinking_before_answer(active.block_id);
        }
        active.live_cache.get_mut().take();
        if !active.exhausted {
            let remaining = ANSWER_DISPLAY_CAP.saturating_sub(self.streaming_text.len());
            let mut end = text.len().min(remaining);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            self.streaming_text.push_str(&text[..end]);
            active.visible.truncate(active.completed_visible_bytes);
            let mut decoder = std::mem::take(&mut active.decoder);
            decoder.push(&text[..end], |line| {
                if active.exhausted {
                    return;
                }
                if active.completed_lines == ANSWER_LINE_LIMIT {
                    active.exhausted = true;
                    return;
                }
                active.completed_lines += 1;
                active.exhausted = !append_answer_line(
                    &mut active.visible,
                    &mut active.filter,
                    &line,
                    self.context_mode,
                    true,
                );
            });
            active.completed_visible_bytes = active.visible.len();
            if !active.exhausted
                && let Some(open) = decoder.open_display_text()
            {
                let open = if decoder.line.truncated {
                    "[long answer line omitted]".to_string()
                } else {
                    open
                };
                let mut filter = active.filter.clone();
                let preview = filter.process_line(&open, self.context_mode);
                active.exhausted = !append_answer_display(&mut active.visible, &preview.join("\n"));
            }
            active.decoder = decoder;
            active.exhausted |= end < text.len();
            if active.exhausted {
                active.visible.push_str(ANSWER_DISPLAY_OMITTED);
            }
        }
        self.active_answer = Some(active);
        self.seal_answer_progress(false);
    }

    fn seal_answer_progress(&mut self, force: bool) {
        let Some(mut active) = self.active_answer.take() else {
            return;
        };
        let pending_bytes = self.streaming_text.len().saturating_sub(active.scan_at);
        let mutable_bytes = active.visible.len().saturating_sub(active.sealed_bytes);
        let has_newline = self.streaming_text[active.scan_at..].contains('\n');
        if !force
            && pending_bytes < active.scan_step
            && !(mutable_bytes <= 16 * 1024 && has_newline)
        {
            self.active_answer = Some(active);
            return;
        }
        active.scan_at = self.streaming_text.len();
        let end = active.sealed_bytes
            + answer_stable_end(
                &active.visible[active.sealed_bytes..active.completed_visible_bytes],
            );
        if end > active.sealed_bytes {
            let mut text = active.visible[active.sealed_bytes..end].to_string();
            if !active.progressive_rows.is_empty() {
                let mut rows = Vec::new();
                push_answer_part(
                    &mut rows,
                    &text,
                    false,
                    false,
                    active.dim_prefix,
                    transcript_render_width(active.render_width),
                );
                if !rows.starts_with(&active.progressive_rows) {
                    self.rollback_answer_blocks(&HashSet::from([active.block_id]));
                    active.sealed_bytes = 0;
                    active.progressive_rows.clear();
                    active.started = false;
                    text = active.visible[..end].to_string();
                }
            }
            self.queue(Line_::AnswerPart {
                block_id: active.block_id,
                text,
                first: !active.started,
                last: false,
                dim_prefix: active.dim_prefix,
                row_start: active.progressive_rows.len(),
                row_end: None,
            });
            active.progressive_rows.clear();
            active.live_cache.get_mut().take();
            active.sealed_bytes = end;
            active.scan_step = ANSWER_SCAN_STEP;
            active.started = true;
            self.assistant_prefix_seen = true;
            self.visual_transaction_pending = true;
        } else {
            active.scan_step = active.scan_step.saturating_mul(2).min(64 * 1024);
        }
        self.active_answer = Some(active);
    }

    fn progressive_answer_rows(&mut self, width: u16) {
        let Some(mut active) = self.active_answer.take() else {
            return;
        };
        let version = (self.streaming_text.len(), active.sealed_bytes, width);
        if active.progressive_version == Some(version) {
            self.active_answer = Some(active);
            return;
        }
        active.progressive_version = Some(version);
        let source = &active.visible[active.sealed_bytes..];
        if source.is_empty() || source.len() > 32 * 1024 || width < 8 {
            self.active_answer = Some(active);
            return;
        }
        let mut depth = 0usize;
        let mut blocks = 0usize;
        let mut progressive = true;
        for event in pulldown_cmark::Parser::new_ext(source, pulldown_cmark::Options::ENABLE_TABLES)
        {
            match event {
                pulldown_cmark::Event::Start(tag) => {
                    if depth == 0 {
                        blocks += 1;
                        progressive &= match tag {
                            pulldown_cmark::Tag::Paragraph
                            | pulldown_cmark::Tag::List(_)
                            | pulldown_cmark::Tag::BlockQuote(_) => true,
                            pulldown_cmark::Tag::CodeBlock(
                                pulldown_cmark::CodeBlockKind::Fenced(info),
                            ) => !matches!(
                                info.split_whitespace()
                                    .next()
                                    .unwrap_or_default()
                                    .to_ascii_lowercase()
                                    .as_str(),
                                "mermaid" | "md" | "markdown"
                            ),
                            _ => false,
                        };
                    }
                    depth += 1;
                }
                pulldown_cmark::Event::End(_) => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        if !progressive || blocks != 1 || source.contains('|') {
            self.active_answer = Some(active);
            return;
        }
        let mut rows = Vec::new();
        push_answer_part(
            &mut rows,
            source,
            false,
            false,
            active.dim_prefix,
            transcript_render_width(width),
        );
        let emitted = active.progressive_rows.len();
        if !rows.starts_with(&active.progressive_rows) {
            self.rollback_answer_blocks(&HashSet::from([active.block_id]));
            active.sealed_bytes = 0;
            active.progressive_rows.clear();
            active.started = false;
            self.active_answer = Some(active);
            self.sync_answer_visibility();
            return;
        }
        let end = rows.len().saturating_sub(1);
        if end > emitted {
            self.queue(Line_::AnswerPart {
                block_id: active.block_id,
                text: source.to_string(),
                first: !active.started,
                last: false,
                dim_prefix: active.dim_prefix,
                row_start: emitted,
                row_end: Some(end),
            });
            active.progressive_rows = rows.drain(..end).collect();
            active.live_cache.get_mut().take();
            active.started = true;
            self.assistant_prefix_seen = true;
            self.visual_transaction_pending = true;
        }
        self.active_answer = Some(active);
    }

    fn consolidate_completed_answer(
        &mut self,
        id: u64,
        text: String,
        dim_prefix: bool,
        include_pending: bool,
    ) {
        let mut remaining = self
            .transcript
            .iter()
            .chain(if include_pending {
                self.prepared_insert_retry.iter()
            } else {
                [].iter()
            })
            .chain(if include_pending {
                self.pending_insert.iter()
            } else {
                [].iter()
            })
            .filter(|line| matches!(line, Line_::AnswerPart { block_id, .. } if *block_id == id))
            .count();
        let mut source = Some(text);
        for items in [
            &mut self.transcript,
            &mut self.prepared_insert_retry,
            &mut self.pending_insert,
        ]
        .into_iter()
        .take(if include_pending { 3 } else { 1 })
        {
            items.retain_mut(|line| {
                if matches!(line, Line_::AnswerPart { block_id, .. } if *block_id == id) {
                    remaining -= 1;
                    if remaining == 0 {
                        *line = Line_::AnswerPart {
                            block_id: id,
                            text: source.take().expect("canonical answer source"),
                            first: true,
                            last: true,
                            dim_prefix,
                            row_start: 0,
                            row_end: None,
                        };
                        true
                    } else {
                        false
                    }
                } else {
                    true
                }
            });
        }
    }

    fn set_answer_width(&mut self, width: u16) {
        if width == 0 {
            return;
        }
        if self.transcript_needs_rebuild
            || (self.transcript_rendered_width != 0 && self.transcript_rendered_width != width)
        {
            for (id, (text, dim_prefix)) in std::mem::take(&mut self.canonical_answers) {
                self.consolidate_completed_answer(id, text, dim_prefix, true);
            }
        }
        if let Some(active) = self.active_answer.as_mut() {
            if active.render_width != 0
                && (active.render_width != width || self.transcript_needs_rebuild)
            {
                self.sync_answer_visibility();
            }
            if let Some(active) = self.active_answer.as_mut() {
                active.render_width = width;
            }
        }
        self.progressive_answer_rows(width);
    }

    fn canonicalize_completed_answers(&mut self) {
        let ready = self.canonical_answers.keys().copied().filter(|id| {
            self.transcript.iter().any(|line| matches!(line, Line_::AnswerPart { block_id, last: true, .. } if block_id == id))
        }).collect::<Vec<_>>();
        for id in ready {
            let Some((text, dim_prefix)) = self.canonical_answers.remove(&id) else {
                continue;
            };
            self.consolidate_completed_answer(id, text, dim_prefix, false);
        }
    }

    fn answer_matches_canonical(&self, active: &ActiveAnswer, rendered: &str) -> bool {
        let mut started = false;
        for line in self
            .transcript
            .iter()
            .chain(&self.prepared_insert_retry)
            .chain(&self.pending_insert)
        {
            if matches!(line, Line_::AnswerPart { block_id, .. } if *block_id == active.block_id) {
                started = true;
            } else if started && Self::answer_block_id(line) != Some(active.block_id) {
                return false;
            }
        }
        let Some(tail) = rendered.get(active.sealed_bytes..) else {
            return false;
        };
        let width = transcript_render_width(active.render_width.max(1));
        let mut expected = Vec::new();
        push_answer_part(
            &mut expected,
            rendered,
            true,
            true,
            active.dim_prefix,
            width,
        );
        let mut remaining = Vec::new();
        push_answer_part(&mut remaining, tail, false, false, active.dim_prefix, width);
        if !remaining.starts_with(&active.progressive_rows) {
            return false;
        }
        let remaining = remaining.into_iter().skip(active.progressive_rows.len());
        let mut closing = Vec::new();
        push_answer_part(&mut closing, "", false, true, active.dim_prefix, width);
        self.transcript.iter()
            .chain(&self.prepared_insert_retry)
            .chain(&self.pending_insert)
            .filter(|line| matches!(line, Line_::AnswerPart { block_id, .. } if *block_id == active.block_id))
            .flat_map(|line| line_to_text(line, width).lines)
            .chain(remaining)
            .chain(closing)
            .eq(expected)
    }

    fn complete_answer(&mut self, full: String) {
        self.complete_answer_display(bounded_answer_text(&full, self.context_mode));
    }

    fn complete_answer_display(&mut self, rendered: String) {
        let new_answer = self.active_answer.is_none();
        let mut active = self
            .active_answer
            .take()
            .unwrap_or_else(|| self.start_answer());
        if new_answer && !rendered.is_empty() {
            self.handoff_thinking_before_answer(active.block_id);
        }
        {
            let previous = &mut active;
            let mismatch = rendered.is_empty()
                || !rendered.starts_with(&previous.visible[..previous.sealed_bytes])
                || (previous.started && !self.answer_matches_canonical(previous, &rendered));
            if mismatch {
                self.rollback_answer_blocks(&HashSet::from([previous.block_id]));
                previous.started = false;
                previous.sealed_bytes = 0;
                previous.progressive_rows.clear();
            }
        }
        if !rendered.is_empty() {
            if active.started {
                self.queue(Line_::AnswerPart {
                    block_id: active.block_id,
                    text: rendered[active.sealed_bytes..].to_string(),
                    first: false,
                    last: true,
                    dim_prefix: active.dim_prefix,
                    row_start: active.progressive_rows.len(),
                    row_end: None,
                });
                self.canonical_answers
                    .insert(active.block_id, (rendered, active.dim_prefix));
                self.provisional_answers.push(active.block_id);
            } else {
                self.queue(Line_::AnswerPart {
                    block_id: active.block_id,
                    text: rendered.clone(),
                    first: true,
                    last: true,
                    dim_prefix: active.dim_prefix,
                    row_start: 0,
                    row_end: None,
                });
                self.canonical_answers
                    .insert(active.block_id, (rendered, active.dim_prefix));
                self.provisional_answers.push(active.block_id);
            }
            self.assistant_prefix_seen = true;
            self.visual_transaction_pending = true;
            self.provisional_answer_chars = self
                .provisional_answer_chars
                .saturating_add(self.stream_chars);
        }
        self.streaming_text.clear();
        self.stream_started_at = None;
        self.stream_chars = 0;
        self.flush_deferred_thinking();
    }

    fn end_answer_turn(&mut self) {
        if self.active_answer.is_some() && !self.streaming_text.trim().is_empty() {
            let exhausted = self
                .active_answer
                .as_ref()
                .is_some_and(|answer| answer.exhausted);
            let mut partial = bounded_answer_text(&self.streaming_text, self.context_mode);
            if exhausted && !partial.ends_with(ANSWER_DISPLAY_OMITTED) {
                partial.push_str(ANSWER_DISPLAY_OMITTED);
            }
            partial.push_str("\n\n[stream ended early; preserved partial response]");
            self.complete_answer_display(partial);
        } else if self.active_answer.is_some() {
            self.complete_answer_display(String::new());
        }
        self.active_answer = None;
        self.provisional_answers.clear();
        self.provisional_answer_chars = 0;
        self.streaming_text.clear();
    }

    fn handoff_thinking_before_answer(&mut self, answer_id: u64) {
        let Some(mut active) = self.active_thinking.take() else {
            return;
        };
        // Finish only a display copy: later provider deltas keep the original decoder/filter.
        let mut preview = ActiveThinking::new(active.block_id, self.context_mode);
        preview.units = active.units.clone();
        preview.units.extend(active.finished_tail());
        preview.queued_units = active.queued_units;
        if let Some(handoff) = active.handoff.as_mut() {
            for boundary in &mut handoff.boundaries {
                let anchored = self.transcript.iter().chain(&self.prepared_insert_retry).chain(&self.pending_insert)
                    .any(|line| matches!(line, Line_::AnswerPart { block_id, .. } if *block_id == boundary.answer_id));
                if !anchored {
                    boundary.answer_id = answer_id;
                }
            }
        }
        preview.handoff = active.handoff.take();
        let raw = std::mem::take(&mut self.streaming_thinking);
        self.reconcile_thinking_handoff(&mut preview, false, &raw, true);
        self.streaming_thinking = raw;
        let previous_end = preview
            .handoff
            .as_ref()
            .map_or(0, |handoff| handoff.units.len());
        let mut boundaries = preview
            .handoff
            .take()
            .map_or_else(Vec::new, |handoff| handoff.boundaries);
        self.queue_active_thinking_units(&mut preview);
        if preview.units.len() > previous_end || boundaries.is_empty() {
            boundaries.push(ThinkingBoundary {
                answer_id,
                raw_bytes: self.streaming_thinking.len(),
                lines: active.completed_lines.saturating_add(usize::from(
                    active.decoder.pending_cr || !active.decoder.line.is_empty(),
                )),
                end: preview.units.len(),
            });
        }
        active.queued_units = preview.queued_units;
        active.handoff = Some(ThinkingHandoff {
            units: preview.units,
            boundaries,
        });
        self.active_thinking = Some(active);
    }

    fn queue_thinking_before_answer(&mut self, active: &mut ActiveThinking) {
        if !self.verbose {
            return;
        }
        let Some(handoff) = active.handoff.as_ref() else {
            return;
        };
        let mut start = 0;
        let mut queued = 0;
        for boundary in &handoff.boundaries {
            let end = boundary.end.min(handoff.units.len()).max(start);
            if start == end {
                continue;
            }
            let units = handoff.units[start..end]
                .iter()
                .map(|unit| Line_::ThinkingUnit {
                    block_id: active.block_id,
                    text: unit.text.clone(),
                    section_start: unit.section_start,
                })
                .collect::<Vec<_>>();
            let mut units = Some(units);
            let mut inserted_at = None;
            for (list_index, items) in [
                &mut self.transcript,
                &mut self.prepared_insert_retry,
                &mut self.pending_insert,
            ]
            .into_iter()
            .enumerate()
            {
                if let Some(index) = items.iter().position(|line| matches!(line, Line_::AnswerPart { block_id, .. } if *block_id == boundary.answer_id)) {
                    let has_gap = index > 0 && matches!(&items[index - 1], Line_::AnswerGap { block_id } if *block_id == boundary.answer_id);
                    let mut inserted = units.take().unwrap();
                    if !has_gap { inserted.push(Line_::ThinkingGap { block_id: active.block_id }); }
                    let index = index - usize::from(has_gap);
                    items.splice(index..index, inserted);
                    inserted_at = Some(list_index);
                    break;
                }
            }
            if let Some(list_index) = inserted_at {
                self.repair_history_spacing();
                self.transcript_needs_rebuild |= list_index < 2;
            } else if self
                .active_answer
                .as_ref()
                .is_none_or(|answer| answer.block_id == boundary.answer_id && !answer.started)
            {
                for unit in units.unwrap() {
                    self.queue(unit);
                }
            } else {
                break;
            }
            queued = end;
            start = end;
        }
        active.queued_units = queued;
        self.visual_transaction_pending |= queued > 0;
    }

    fn reconcile_thinking_handoff(
        &mut self,
        active: &mut ActiveThinking,
        revised: bool,
        raw: &str,
        allow_open: bool,
    ) {
        let Some(handoff) = active.handoff.as_ref() else {
            return;
        };
        if !revised
            && handoff.boundaries.last().is_some_and(|boundary| {
                raw.get(..boundary.raw_bytes)
                    .is_some_and(|prefix| prefix.ends_with(['\r', '\n', '\u{2028}', '\u{2029}']))
            })
        {
            return;
        }
        // Logical lines, not display-unit counts: one privacy-filtered line may expand into several units.
        let mut line_ends = thinking_line_boundaries(raw).filter(|&end| {
            allow_open || raw[..end].ends_with(['\r', '\n', '\u{2028}', '\u{2029}'])
        });
        let mut replay = ActiveThinking::new(active.block_id, self.context_mode);
        let mut start = 0;
        let mut lines = 0;
        let mut boundaries = handoff.boundaries.clone();
        let mut tail = Vec::new();
        for boundary in &mut boundaries {
            let mut end = start;
            while lines < boundary.lines {
                let Some(next) = line_ends.next() else {
                    if !allow_open {
                        return;
                    }
                    break;
                };
                lines += 1;
                end = next;
            }
            boundary.lines = lines;
            replay.push(&raw[start..end]);
            start = end;
            tail = replay.finished_tail();
            boundary.raw_bytes = end;
            boundary.end = replay.units.len() + tail.len();
        }
        let mut units = replay.units;
        units.extend(tail);
        let changed = revised || units != handoff.units;
        if changed {
            self.rollback_active_thinking_display(active);
        }
        active.handoff = Some(ThinkingHandoff { units, boundaries });
        if changed {
            self.queue_thinking_before_answer(active);
        }
    }

    fn refresh_deferred_thinking_privacy(&mut self) {
        let mut completed = std::mem::take(&mut self.provisional_thinking);
        for active in &mut completed {
            if active.context_mode == self.context_mode || active.queued_units >= active.units.len()
            {
                continue;
            }
            let Some(raw) = active.deferred_source.take() else {
                active.units.truncate(active.queued_units);
                active.units.push(ThinkingDisplayUnit {
                    text: DEFERRED_THINKING_OMITTED.into(),
                    section_start: true,
                });
                active.context_mode = self.context_mode;
                continue;
            };
            self.rollback_active_thinking_display(active);
            let mut replay = ActiveThinking::new(active.block_id, self.context_mode);
            replay.committed = active.committed;
            replay.handoff = active.handoff.take();
            replay.push(&raw);
            replay.finish();
            self.reconcile_thinking_handoff(&mut replay, true, &raw, true);
            replay.deferred_source = Some(raw);
            *active = replay;
        }
        self.provisional_thinking = completed;
    }

    fn flush_deferred_thinking(&mut self) {
        if self.active_answer.is_some() {
            return;
        }
        self.refresh_deferred_thinking_privacy();
        let mut completed = std::mem::take(&mut self.provisional_thinking);
        for active in &mut completed {
            if self.verbose {
                self.queue_active_thinking_units(active);
            } else {
                active.queued_units = active.units.len();
            }
        }
        for active in &mut completed {
            if active.queued_units == active.units.len() {
                active.deferred_source = None;
            }
        }
        completed.retain(|active| !active.committed || active.queued_units < active.units.len());
        self.provisional_thinking = completed;
        if let Some(mut active) = self.active_thinking.take() {
            let raw = std::mem::take(&mut self.streaming_thinking);
            self.reconcile_thinking_handoff(&mut active, false, &raw, false);
            self.streaming_thinking = raw;
            self.queue_active_thinking_units(&mut active);
            self.active_thinking = Some(active);
        }
    }

    fn queue_active_thinking_units(&mut self, active: &mut ActiveThinking) {
        if !self.verbose
            || self.active_answer.is_some()
            || active
                .handoff
                .as_ref()
                .is_some_and(|handoff| !active.units.starts_with(&handoff.units))
            || active.queued_units >= active.units.len()
        {
            return;
        }
        for unit in &active.units[active.queued_units..] {
            self.queue(Line_::ThinkingUnit {
                block_id: active.block_id,
                text: unit.text.clone(),
                section_start: unit.section_start,
            });
        }
        active.queued_units = active.units.len();
        self.visual_transaction_pending = true;
    }

    fn start_active_thinking(&mut self) -> ActiveThinking {
        let block_id = self.next_thinking_block_id;
        self.next_thinking_block_id = self.next_thinking_block_id.wrapping_add(1).max(1);
        ActiveThinking::new(block_id, self.context_mode)
    }

    fn apply_thinking_delta(&mut self, text: String) {
        let mut active = self
            .active_thinking
            .take()
            .unwrap_or_else(|| self.start_active_thinking());
        self.streaming_thinking.push_str(&text);
        active.push(&text);
        if self.active_answer.is_none() && active.handoff.is_some() {
            let raw = std::mem::take(&mut self.streaming_thinking);
            self.reconcile_thinking_handoff(&mut active, false, &raw, false);
            self.streaming_thinking = raw;
        }
        self.queue_active_thinking_units(&mut active);
        self.active_thinking = Some(active);
    }

    fn thinking_block_id(line: &Line_) -> Option<u64> {
        match line {
            Line_::ThinkingGap { block_id } | Line_::ThinkingUnit { block_id, .. } => {
                Some(*block_id)
            }
            _ => None,
        }
    }

    fn retain_without_thinking_blocks(items: &mut Vec<Line_>, discarded: &HashSet<u64>) -> bool {
        let before = items.len();
        items.retain(|line| {
            Self::thinking_block_id(line).is_none_or(|block_id| !discarded.contains(&block_id))
        });
        items.len() != before
    }

    fn rollback_thinking_blocks(&mut self, discarded: &HashSet<u64>) {
        if discarded.is_empty() {
            return;
        }
        let pending_removed =
            Self::retain_without_thinking_blocks(&mut self.pending_insert, discarded);
        let retry_removed =
            Self::retain_without_thinking_blocks(&mut self.prepared_insert_retry, discarded);
        let transcript_removed =
            Self::retain_without_thinking_blocks(&mut self.transcript, discarded);
        if retry_removed || transcript_removed {
            self.transcript_needs_rebuild = true;
        }
        if pending_removed || retry_removed || transcript_removed {
            self.repair_history_spacing();
            self.visual_transaction_pending = true;
        }
    }

    fn rollback_active_thinking_display(&mut self, active: &mut ActiveThinking) {
        self.rollback_thinking_blocks(&HashSet::from([active.block_id]));
        active.queued_units = 0;
    }

    fn replay_active_thinking(
        &mut self,
        mut previous: ActiveThinking,
        raw: &str,
    ) -> ActiveThinking {
        self.rollback_active_thinking_display(&mut previous);
        let mut active = ActiveThinking::new(previous.block_id, self.context_mode);
        active.handoff = previous.handoff;
        active.push(raw);
        active
    }

    fn discard_open_thinking_block(&mut self) {
        if let Some(mut active) = self.active_thinking.take() {
            self.rollback_active_thinking_display(&mut active);
        }
        self.streaming_thinking.clear();
    }

    fn discard_uncommitted_thinking(&mut self) {
        let mut discarded = HashSet::new();
        self.provisional_thinking.retain(|thinking| {
            if thinking.committed {
                true
            } else {
                discarded.insert(thinking.block_id);
                false
            }
        });
        if let Some(thinking) = self.active_thinking.take() {
            discarded.insert(thinking.block_id);
        }
        self.streaming_thinking.clear();
        self.rollback_thinking_blocks(&discarded);
    }

    fn commit_thinking_preview(&mut self) {
        for thinking in &mut self.provisional_thinking {
            thinking.committed = true;
        }
        self.provisional_thinking
            .retain(|thinking| thinking.queued_units < thinking.units.len());
        self.flush_deferred_thinking();
    }

    // Nothing re-streams after a turn boundary, so sealed thinking history stays
    // put even when the turn failed; only the never-sealed open tail is dropped.
    fn commit_turn_thinking(&mut self) {
        self.flush_deferred_thinking();
        self.provisional_thinking.clear();
        self.active_thinking = None;
        self.streaming_thinking.clear();
    }

    fn sync_active_thinking_visibility(&mut self) {
        self.refresh_deferred_thinking_privacy();
        let Some(previous) = self.active_thinking.take() else {
            return;
        };
        let raw = std::mem::take(&mut self.streaming_thinking);
        let mut active = self.replay_active_thinking(previous, &raw);
        if let Some(handoff) = active.handoff.as_mut() {
            let mut replay = ActiveThinking::new(active.block_id, self.context_mode);
            let mut start = 0;
            let mut tail = Vec::new();
            for boundary in &mut handoff.boundaries {
                replay.push(&raw[start..boundary.raw_bytes]);
                start = boundary.raw_bytes;
                tail = replay.finished_tail();
                boundary.end = replay.units.len() + tail.len();
            }
            handoff.units = replay.units;
            handoff.units.extend(tail);
            self.queue_thinking_before_answer(&mut active);
        }
        self.streaming_thinking = raw;
        self.queue_active_thinking_units(&mut active);
        self.active_thinking = Some(active);
    }

    fn complete_thinking(&mut self, full: String) {
        if full.is_empty() {
            self.discard_open_thinking_block();
            return;
        }

        let streamed = std::mem::take(&mut self.streaming_thinking);
        let mut active = self
            .active_thinking
            .take()
            .unwrap_or_else(|| self.start_active_thinking());
        let revised = !full.starts_with(&streamed);
        if let Some(extra) = full.strip_prefix(streamed.as_str()) {
            active.push(extra);
        } else {
            active = self.replay_active_thinking(active, &full);
            self.thinking_reconcile_mismatches =
                self.thinking_reconcile_mismatches.saturating_add(1);
            self.push_debug_event(format!(
                "thinking reconcile mismatch · {} · count {}",
                self.api_family, self.thinking_reconcile_mismatches
            ));
        }
        active.finish();
        self.reconcile_thinking_handoff(&mut active, revised, &full, true);
        self.queue_active_thinking_units(&mut active);
        if !self.verbose {
            active.queued_units = active.units.len();
        }
        if active.queued_units < active.units.len() {
            let retained = self
                .provisional_thinking
                .iter()
                .filter_map(|thinking| thinking.deferred_source.as_ref())
                .map(String::len)
                .sum::<usize>();
            if full.len() <= DEFERRED_THINKING_SOURCE_CAP.saturating_sub(retained) {
                active.deferred_source = Some(full);
            } else {
                active.units.truncate(active.queued_units);
                active.units.push(ThinkingDisplayUnit {
                    text: DEFERRED_THINKING_OMITTED.into(),
                    section_start: true,
                });
            }
        }
        self.provisional_thinking.push(active);
    }

    fn line_needs_history_spacing(line: &Line_) -> bool {
        matches!(
            line,
            Line_::Assistant { .. }
                | Line_::AnswerPart { .. }
                | Line_::Tool { .. }
                | Line_::ThinkingUnit { .. }
        )
    }

    fn line_precedes_history_spacing(line: &Line_) -> bool {
        Self::line_needs_history_spacing(line)
            || matches!(line, Line_::Warn(_) | Line_::SteeringDelivered { .. })
            || matches!(line, Line_::Info(text) if objective_status_text(text).is_some() || phase_status_text(text).is_some())
    }

    fn same_thinking_block(left: &Line_, right: &Line_) -> bool {
        matches!(
            (Self::thinking_block_id(left), Self::thinking_block_id(right)),
            (Some(left), Some(right)) if left == right
        )
    }

    fn spacing_needed_between(left: &Line_, right: &Line_) -> bool {
        !matches!(
            left,
            Line_::Blank | Line_::ThinkingGap { .. } | Line_::AnswerGap { .. }
        ) && !matches!(
            right,
            Line_::Blank | Line_::ThinkingGap { .. } | Line_::AnswerGap { .. }
        ) && Self::line_precedes_history_spacing(left)
            && Self::line_needs_history_spacing(right)
            && !Self::same_thinking_block(left, right)
            && Self::answer_block_id(left).is_none_or(|id| Self::answer_block_id(right) != Some(id))
    }

    fn repair_spacing_within(items: &mut Vec<Line_>) {
        let mut repaired = Vec::with_capacity(items.len());
        for line in std::mem::take(items) {
            if repaired
                .last()
                .is_some_and(|previous| Self::spacing_needed_between(previous, &line))
            {
                repaired.push(Line_::Blank);
            }
            repaired.push(line);
        }
        *items = repaired;
    }

    fn repair_spacing_boundary(left: &[Line_], right: &mut Vec<Line_>) {
        let Some(previous) = left.last() else {
            return;
        };
        if right
            .first()
            .is_some_and(|next| Self::spacing_needed_between(previous, next))
        {
            right.insert(0, Line_::Blank);
        }
    }

    fn repair_history_spacing(&mut self) {
        Self::repair_spacing_within(&mut self.transcript);
        Self::repair_spacing_within(&mut self.prepared_insert_retry);
        Self::repair_spacing_within(&mut self.pending_insert);
        Self::repair_spacing_boundary(&self.transcript, &mut self.prepared_insert_retry);
        if self.prepared_insert_retry.is_empty() {
            Self::repair_spacing_boundary(&self.transcript, &mut self.pending_insert);
        } else {
            Self::repair_spacing_boundary(&self.prepared_insert_retry, &mut self.pending_insert);
        }
    }

    fn last_line_needs_history_spacing(&self) -> bool {
        self.last_history_line()
            .is_some_and(Self::line_precedes_history_spacing)
    }

    fn reset_slash_completion_selection(&mut self) {
        if self.input.trim_start().starts_with('/') {
            self.slash_acomp_sel = Some(0);
        } else {
            self.slash_acomp_sel = None;
        }
        self.slash_acomp_scroll = 0;
    }

    fn clear_slash_completion_selection(&mut self) {
        self.slash_acomp_sel = None;
        self.slash_acomp_scroll = 0;
    }

    fn sync_slash_completion_window(
        &mut self,
        completions_len: usize,
        visible_count: usize,
    ) -> Option<(usize, usize)> {
        if completions_len == 0 || visible_count == 0 {
            self.clear_slash_completion_selection();
            return None;
        }
        let visible = completions_len
            .min(visible_count)
            .min(SLASH_COMPLETION_MAX_VISIBLE);
        let selected = self
            .slash_acomp_sel
            .unwrap_or(0)
            .min(completions_len.saturating_sub(1));
        self.slash_acomp_sel = Some(selected);
        if selected < self.slash_acomp_scroll {
            self.slash_acomp_scroll = selected;
        } else if selected >= self.slash_acomp_scroll.saturating_add(visible) {
            self.slash_acomp_scroll = selected.saturating_add(1).saturating_sub(visible);
        }
        let max_scroll = completions_len.saturating_sub(visible);
        self.slash_acomp_scroll = self.slash_acomp_scroll.min(max_scroll);
        Some((selected, self.slash_acomp_scroll))
    }

    fn move_slash_completion_selection(&mut self, delta: isize) -> bool {
        let completions_len = slash_completions(&self.input).len();
        if completions_len == 0 {
            self.clear_slash_completion_selection();
            return false;
        }
        let current = self
            .slash_acomp_sel
            .unwrap_or(0)
            .min(completions_len.saturating_sub(1));
        let next = ((current as isize + delta).rem_euclid(completions_len as isize)) as usize;
        self.slash_acomp_sel = Some(next);
        self.sync_slash_completion_window(completions_len, SLASH_COMPLETION_MAX_VISIBLE);
        true
    }

    fn accept_slash_completion(&mut self) -> bool {
        let completions = slash_completions(&self.input);
        if completions.is_empty() {
            return false;
        }
        let idx = self
            .slash_acomp_sel
            .unwrap_or(0)
            .min(completions.len().saturating_sub(1));
        self.replace_input(completions[idx].text.clone());
        self.reset_slash_completion_selection();
        true
    }

    fn replace_input(&mut self, input: String) {
        self.input = input;
        self.cursor = self.input.len();
        self.input_preview_spans.clear();
        self.input_display_override = None;
    }

    fn clear_input(&mut self) {
        self.replace_input(String::new());
    }

    fn login_input_active(&self) -> bool {
        self.pending_login_provider.is_some() || !self.login_input.is_empty()
    }

    fn clear_login_input(&mut self) {
        clear_secret_string(&mut self.login_input);
        self.login_cursor = 0;
    }

    fn take_login_input(&mut self) -> String {
        self.login_cursor = 0;
        std::mem::take(&mut self.login_input)
    }

    fn move_composer_to_login_input_if_secret(&mut self) -> bool {
        if !crate::slash_login_contains_secret(&self.input) {
            return false;
        }
        self.clear_login_input();
        self.login_input = std::mem::take(&mut self.input);
        self.login_cursor = self.cursor.min(self.login_input.len());
        self.cursor = 0;
        self.input_preview_spans.clear();
        self.input_display_override = None;
        self.history_idx = None;
        if let Some(mut secret) = self.pending_secret_send.take() {
            clear_secret_string(&mut secret);
        }
        true
    }

    fn insert_login_input_str(&mut self, text: &str) {
        self.login_input.insert_str(self.login_cursor, text);
        self.login_cursor += text.len();
    }

    fn remove_login_input_range(&mut self, start: usize, end: usize) {
        self.login_input.replace_range(start..end, "");
        self.login_cursor = self.login_cursor.min(self.login_input.len());
    }

    fn insert_input_str(&mut self, text: &str) {
        let at = self.cursor;
        self.input.insert_str(at, text);
        let len = text.len();
        for span in &mut self.input_preview_spans {
            if at <= span.start {
                span.start += len;
                span.end += len;
            } else if at < span.end {
                span.end += len;
                span.words = count_words(&self.input[span.start..span.end]);
            }
        }
        self.cursor += len;
    }

    fn insert_input_char(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.insert_input_str(c.encode_utf8(&mut buf));
    }

    fn remove_input_range(&mut self, start: usize, end: usize) {
        self.input.replace_range(start..end, "");
        if start < end {
            let len = end - start;
            for span in &mut self.input_preview_spans {
                if end <= span.start {
                    span.start -= len;
                    span.end -= len;
                } else if start >= span.end {
                    continue;
                } else if start <= span.start && end >= span.end {
                    span.end = span.start;
                    span.words = 0;
                } else {
                    let overlap_start = start.max(span.start);
                    let overlap_end = end.min(span.end);
                    span.end -= overlap_end.saturating_sub(overlap_start);
                    if start < span.start {
                        let prefix_removed = span.start - start;
                        span.start -= prefix_removed;
                        span.end -= prefix_removed;
                    }
                    if span.start < span.end && span.end <= self.input.len() {
                        span.words = count_words(&self.input[span.start..span.end]);
                    }
                }
            }
        }
        self.cursor = self.cursor.min(self.input.len());
        self.refresh_input_display_override();
    }

    fn refresh_input_display_override(&mut self) {
        let input_len = self.input.len();
        self.input_preview_spans.retain(|span| {
            span.start < span.end
                && span.end <= input_len
                && self.input.is_char_boundary(span.start)
                && self.input.is_char_boundary(span.end)
                && span.words > PASTE_WORD_THRESHOLD
        });
        self.input_display_override =
            abstract_input_with_spans(&self.input, &self.input_preview_spans);
    }

    fn set_transcript_layout(&mut self, layout: TranscriptLayoutState) {
        self.transcript_area = layout.transcript_area;
        self.input_area = layout.input_area;
        self.live_indicator_lines = layout.live_indicator_lines;
        self.live_indicator_top_padding = layout.live_indicator_top_padding;
        self.live_indicator_visible = layout.live_indicator_visible;
        self.live_indicator_scroll_start = layout.live_indicator_scroll_start;
        self.live_indicator_scroll_end = layout.live_indicator_scroll_end;
        self.transcript_line_layout = layout.transcript_line_layout;
        self.live_indicator_line_layout = layout.live_indicator_line_layout;
        self.live_indicator_text = layout.live_indicator_text;
        self.live_indicator_height = layout.live_indicator_lines.min(u16::MAX as usize) as u16;
        self.transcript_hover_expandable = None;
    }

    fn tool_tag_for(&mut self, call_id: &str) -> String {
        if let Some(tag) = self.call_tags.get(call_id) {
            return tag.clone();
        }
        self.call_tag_seq = self.call_tag_seq.saturating_add(1);
        let tag = format!("#{}.{}", self.turn_seq, self.call_tag_seq);
        self.call_tags.insert(call_id.to_string(), tag.clone());
        tag
    }

    fn pseudo_tool_display_text(&self, text: &str) -> String {
        pseudo_tool_protocol_text_for_context(text, self.context_mode)
    }

    fn apply_slash_output(&mut self, output: String, structured: bool) {
        self.push_debug_event(format!("slash/system · {}", sanitize_display_text(&output)));
        self.compacting = false;
        self.compacting_resume_busy = false;
        self.end_answer_turn();
        self.discard_open_thinking_block();
        self.stream_started_at = None;
        self.stream_chars = 0;
        self.live_tools.clear();
        self.set_agent_busy(false);
        self.status = phase_status_text(&output).unwrap_or_else(|| "ready".into());
        if structured {
            self.queue(Line_::Slash(output));
        } else {
            self.queue(Line_::Info(output));
        }
    }

    fn apply_event(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::TurnStart => {
                self.end_answer_turn();
                self.commit_turn_thinking();
                self.push_debug_event("turn start");
                self.compacting = false;
                self.compacting_resume_busy = false;
                self.set_agent_busy(true);
                self.status = "scroll: live".into();
                self.external_telemetry = ExternalTelemetry::default();
                self.retry_status = None;
                self.turn_seq = self.turn_seq.saturating_add(1);
                self.call_tag_seq = 0;
                self.turn_tool_counts.clear();
                self.turn_error_count = 0;
                self.turn_start_at = Some(Instant::now());
            }
            AgentEvent::HistoryContextUpdated { chars, tokens } => {
                self.history_chars = chars as u64;
                self.last_turn_context_tokens =
                    tokens.unwrap_or_else(|| ((self.history_chars.saturating_add(3)) / 4).max(1));
            }
            AgentEvent::TextDelta(t) => {
                if t.is_empty() {
                    return;
                }
                self.push_debug_event(format!("text delta · {} chars", t.chars().count()));
                self.retry_status = None;
                if self.stream_started_at.is_none() {
                    self.stream_started_at = Some(Instant::now());
                    if self.agent_busy {
                        self.status = "scroll: live".into();
                    }
                }
                let char_count = t.chars().count() as u64;
                self.stream_chars = self.stream_chars.saturating_add(char_count);
                self.history_chars = self.history_chars.saturating_add(char_count);
                self.push_answer_delta(&t);
            }
            AgentEvent::TextBlockComplete(full) => {
                self.push_debug_event(format!(
                    "assistant block complete · {} chars",
                    full.chars().count()
                ));
                if full.is_empty() && self.stream_chars > 0 {
                    self.history_chars = self.history_chars.saturating_sub(self.stream_chars);
                }
                self.complete_answer(full);
            }
            AgentEvent::ThinkingDelta(t) => {
                self.push_debug_event(format!("thinking delta · {} chars", t.chars().count()));
                self.retry_status = None;
                self.apply_thinking_delta(t);
                if self.streaming_text.is_empty() && self.stream_started_at.is_none() {
                    self.status = "scroll: live".into();
                }
            }
            AgentEvent::ThinkingBlockComplete(full) => {
                self.push_debug_event(format!(
                    "thinking block complete · {} words",
                    full.split_whitespace().count()
                ));
                let word_count = full.split_whitespace().count();
                let has_content = !full.is_empty();
                self.complete_thinking(full);
                if has_content {
                    self.status = if self.verbose {
                        format!("thinking visible ({} words)", word_count)
                    } else {
                        format!("thinking hidden ({} words)", word_count)
                    };
                }
            }
            AgentEvent::ThinkingPreviewDiscarded => {
                self.push_debug_event("thinking preview discarded before retry");
                self.discard_uncommitted_thinking();
            }
            AgentEvent::ThinkingPreviewCommitted => {
                self.commit_thinking_preview();
                self.commit_answer_preview();
            }
            AgentEvent::ToolCallPreview {
                call_id,
                name,
                summary,
            } => {
                self.push_debug_event(format!("tool preview · {name} · {call_id}"));
                let call_tag = self.tool_tag_for(&call_id);
                if let Some(existing) = self.live_tools.iter_mut().find(|t| t.call_id == call_id) {
                    if existing.summary.is_empty() {
                        existing.summary = summary;
                    }
                    existing.name = name;
                } else {
                    self.live_tools.push(LiveTool {
                        call_id,
                        call_tag,
                        name,
                        summary,
                        running: false,
                        started: None,
                        phase: None,
                    });
                }
            }
            AgentEvent::ToolCallStart {
                call_id,
                name,
                summary,
            } => {
                self.push_debug_event(format!("tool start · {name} · {call_id}"));
                self.upsert_backend_output(&call_id, &name, &summary, true, true);
                let preferred_tag = self.tool_tag_for(&call_id);
                let match_idx = self
                    .live_tools
                    .iter()
                    .position(|entry| entry.call_id == call_id)
                    .or_else(|| {
                        self.live_tools
                            .iter()
                            .position(|entry| !entry.running && entry.name == name)
                    });

                if let Some(i) = match_idx {
                    let mut final_tag = preferred_tag;
                    if self.live_tools[i].call_id != call_id {
                        final_tag = self.live_tools[i].call_tag.clone();
                        self.call_tags.insert(call_id.clone(), final_tag.clone());
                    }
                    let entry = &mut self.live_tools[i];
                    entry.call_id = call_id.clone();
                    entry.running = true;
                    entry.started = Some(Instant::now());
                    entry.phase = None;
                    entry.call_tag = final_tag;
                    entry.name = name.clone();
                    if !summary.is_empty() {
                        entry.summary = summary.clone();
                    }
                } else {
                    self.live_tools.push(LiveTool {
                        call_id,
                        call_tag: preferred_tag,
                        name: name.clone(),
                        summary,
                        running: true,
                        started: Some(Instant::now()),
                        phase: None,
                    });
                }
                self.retry_status = None;
                self.status = format!("running {name}");
            }
            AgentEvent::ToolCallResult {
                call_id,
                name,
                ok,
                preview,
                content,
            } => {
                self.push_debug_event(format!(
                    "tool result · {name} · {} · {} lines",
                    if ok { "ok" } else { "error" },
                    content.lines().count()
                ));
                self.upsert_backend_output(&call_id, &name, &preview, false, false);
                let call_tag = self.tool_tag_for(&call_id);
                let idx = self
                    .live_tools
                    .iter()
                    .position(|t| t.call_id == call_id && t.running)
                    .or_else(|| {
                        self.live_tools
                            .iter()
                            .position(|t| t.call_id == call_id || (t.name == name && t.running))
                    })
                    .or_else(|| self.live_tools.iter().position(|t| t.name == name));
                let (n, mut summary, started_at) = if let Some(i) = idx {
                    let t = self.live_tools.remove(i);
                    (t.name, t.summary, t.started)
                } else {
                    (name.clone(), String::new(), None)
                };
                let duration_secs = started_at.map(|t| t.elapsed().as_secs()).unwrap_or(0);
                let denied = !ok && content.contains("permission denied");
                if !preview.is_empty() {
                    summary = preview;
                }

                self.retry_status = None;

                if ok && !content.is_empty() && content_has_more_than_preview(&content) {
                    self.last_expandable = Some(ExpandableBlock {
                        name: n.clone(),
                        expanded: false,
                    });
                } else {
                    self.last_expandable = None;
                }
                *self.turn_tool_counts.entry(n.clone()).or_insert(0) += 1;
                if !ok {
                    self.turn_error_count += 1;
                }
                let lines_count = content.lines().count();
                if matches!(n.as_str(), "todo_read" | "todo_write")
                    && let Some(items) = todo_items_from_content(&content)
                {
                    self.set_todo_items(items);
                }
                let chunk = ToolChunk {
                    call_tag: call_tag.clone(),
                    summary: summary.clone(),
                    content: content.clone(),
                };
                self.queue(Line_::Tool {
                    call_tag,
                    name: n.clone(),
                    summary,
                    ok: Some(ok),
                    content,
                    group_count: 1,
                    group_lines: lines_count,
                    group_chunks: vec![chunk],
                    duration_secs,
                    denied,
                    dim: false,
                    density_rank: 1,
                    expanded: false,
                });
                self.status = "thinking".into();
            }
            AgentEvent::RuntimeView {
                pack,
                title,
                markdown,
            } => {
                self.push_debug_event(format!("runtime view · {pack} · {title}"));
                self.queue(Line_::RuntimeView {
                    pack,
                    title,
                    markdown,
                });
            }
            AgentEvent::PackStart { .. } => {}
            AgentEvent::ToolOutputDelta {
                call_id,
                name,
                stream,
                text,
            } => {
                if stream == "progress" {
                    if let Some(tool) = self
                        .live_tools
                        .iter_mut()
                        .find(|tool| tool.running && tool.call_id == call_id && tool.name == name)
                        && let Some((label, _)) = text.split_once(" · ")
                    {
                        tool.phase = Some((label.to_owned(), Instant::now()));
                    }
                } else {
                    self.apply_backend_output_delta(call_id, name, stream, text);
                }
            }
            AgentEvent::LocalAuthPrompt { tool, message } => {
                self.push_debug_event(format!("local auth prompt · {tool}"));
                self.status = "local sudo prompt".into();
                self.queue(Line_::LocalAuth { tool, message });
            }
            AgentEvent::LoginInputMode { provider } => {
                self.path_picker = None;
                self.close_resume_picker();
                self.clear_login_input();
                clear_secret_string(&mut self.input);
                self.cursor = 0;
                self.input_preview_spans.clear();
                self.input_display_override = None;
                self.history_idx = None;
                self.set_agent_busy(false);
                self.pending_login_provider = provider;
                self.status = self
                    .pending_login_provider
                    .as_ref()
                    .map(|provider| format!("waiting for {provider} credentials · input masked"))
                    .unwrap_or_else(|| "ready".to_string());
            }
            AgentEvent::ToolBatchStart {
                batch_id,
                call_ids,
                labels: _,
            } => {
                self.push_debug_event(format!(
                    "tool batch start · {batch_id} · {} calls",
                    call_ids.len()
                ));
            }
            AgentEvent::ToolBatchEnd {
                batch_id,
                call_ids,
                labels: _,
                failed,
            } => {
                self.push_debug_event(format!(
                    "tool batch end · {batch_id} · {} calls · {failed} failed",
                    call_ids.len()
                ));
            }
            AgentEvent::UsageUpdate { turn, session } => {
                self.usage = session;
                // `turn` is the single request that just completed. After the
                // provider-side normalization, input/cache_read/cache_create
                // are disjoint sets across every supported provider, so the
                // actual context the model saw is their sum.
                let turn_ctx = turn.context_tokens();
                if turn_ctx > 0 {
                    self.last_turn_context_tokens = turn_ctx;
                    self.history_chars = turn_ctx.saturating_mul(4);
                } else {
                    self.last_turn_context_tokens =
                        ((self.history_chars.saturating_add(3)) / 4).max(1);
                }
            }
            AgentEvent::HttpRetry {
                attempt,
                wait_secs,
                reason,
            } => {
                self.discard_uncommitted_thinking();
                self.history_chars = self.history_chars.saturating_sub(
                    self.stream_chars
                        .saturating_add(self.provisional_answer_chars),
                );
                self.stream_chars = 0;
                self.provisional_answer_chars = 0;
                self.discard_answer_preview();
                self.push_debug_event(format!(
                    "provider retry · attempt {attempt} · wait {wait_secs}s · {reason}"
                ));
                self.retry_status = Some(format!("retry backoff {attempt}"));
                self.status = format!("retry backoff {attempt}");
                if attempt == 1 {
                    self.queue(Line_::Retry(format!(
                        "retry {attempt} ({reason}) in {wait_secs}s"
                    )));
                }
            }
            AgentEvent::ExternalTelemetry { telemetry } => {
                self.external_telemetry = telemetry;
            }
            AgentEvent::TurnDiagnostics {
                provider,
                api_family,
                auth_source,
                model,
                context_window,
                last_retry_reason,
                workaround_fired,
                context_mode,
                ..
            } => {
                self.push_debug_event(format!(
                    "turn diagnostics · {provider}/{model} · {api_family} · auth {auth_source}"
                ));
                self.provider_label = provider;
                self.api_family = api_family;
                self.auth_source = auth_source;
                self.model = model;
                if let Some(context_window) = context_window.filter(|tokens| *tokens > 0) {
                    self.context_window_tokens = context_window;
                }
                self.last_retry_reason = last_retry_reason;
                if let Some(context_mode) = context_mode
                    && self.context_mode != context_mode
                {
                    self.context_mode = context_mode;
                    self.sync_active_thinking_visibility();
                    self.sync_answer_visibility();
                }
                self.workaround_fired = workaround_fired;
            }
            AgentEvent::BackgroundCompactionSetting { enabled } => {
                self.push_debug_event(format!("background compaction setting · {enabled}"));
                if !enabled {
                    self.background_compaction = None;
                }
            }
            AgentEvent::ThinkingEffortChanged { effort } => {
                self.push_debug_event(format!("thinking effort changed · {}", effort.as_str()));
                self.thinking_effort = effort;
            }
            AgentEvent::ReasoningModeChanged { mode } => {
                self.push_debug_event(format!("reasoning mode changed · {}", mode.as_str()));
                self.reasoning_mode = mode;
            }
            AgentEvent::ApprovalProfileChanged { profile } => {
                self.push_debug_event(format!("approval profile changed · {}", profile.as_str()));
                self.approval_profile = profile;
            }
            AgentEvent::RuntimeControl(s) => {
                self.push_debug_event(format!("runtime control · {}", sanitize_display_text(&s)));
                self.status = "runtime control applied".into();
                self.queue(Line_::Info(s));
            }
            AgentEvent::RuntimeControlApplied {
                commands,
                stream_aborted,
                ..
            } => {
                self.push_debug_event(format!(
                    "runtime control applied · commands={commands} abort={stream_aborted}"
                ));
                if stream_aborted {
                    self.history_chars = self.history_chars.saturating_sub(
                        self.stream_chars
                            .saturating_add(self.provisional_answer_chars),
                    );
                    self.provisional_answer_chars = 0;
                    self.discard_answer_preview();
                    self.discard_uncommitted_thinking();
                    self.stream_started_at = None;
                    self.stream_chars = 0;
                }
                self.status = if stream_aborted {
                    "runtime changed; restarting request".into()
                } else {
                    "runtime control applied".into()
                };
            }
            AgentEvent::Info(s) => {
                self.push_debug_event(format!("info · {}", sanitize_display_text(&s)));
                if let Some(status) = phase_status_text(&s) {
                    self.status = status;
                }
                self.queue(Line_::Info(s));
            }
            AgentEvent::Warn(s) => {
                self.push_debug_event(format!("warn · {}", sanitize_display_text(&s)));
                self.queue(Line_::Warn(s));
            }
            AgentEvent::Error(s) => {
                self.push_debug_event(format!("error · {}", sanitize_display_text(&s)));
                self.queue(Line_::Error(s));
            }
            AgentEvent::Slash(s) => self.apply_slash_output(s, false),
            AgentEvent::StructuredSlash(s) => self.apply_slash_output(s, true),
            AgentEvent::TurnEnd { failed, .. } => {
                self.push_debug_event(if failed {
                    "turn end · failed"
                } else {
                    "turn end"
                });
                self.compacting = false;
                self.compacting_resume_busy = false;
                if failed {
                    self.turn_error_count = self.turn_error_count.saturating_add(1);
                }
                if let Some((tool_total, tool_summary)) = turn_tool_summary(&self.turn_tool_counts)
                {
                    let elapsed = self
                        .turn_start_at
                        .map(|t| format_duration(t.elapsed().as_secs()))
                        .unwrap_or_default();
                    let error_note = if self.turn_error_count > 0 {
                        format!(
                            " · {} error{}",
                            self.turn_error_count,
                            if self.turn_error_count > 1 { "s" } else { "" }
                        )
                    } else {
                        " · no errors".to_string()
                    };
                    let tool_noun = if tool_total == 1 { "tool" } else { "tools" };
                    self.queue(Line_::Info(format!(
                        "{tool_total} {tool_noun} · {elapsed}{error_note} · {tool_summary}",
                    )));
                }
                self.end_answer_turn();
                self.set_agent_busy(false);
                self.status = "ready".into();
                self.retry_status = None;
                self.stream_started_at = None;
                self.stream_chars = 0;
                self.commit_turn_thinking();
                self.live_tools.clear();
            }
            AgentEvent::BackgroundCompaction { job_id, phase, .. } => {
                if phase == "running" {
                    self.background_compaction = Some((job_id, phase));
                } else if matches!(phase.as_str(), "ready" | "waiting") {
                    if self
                        .background_compaction
                        .as_ref()
                        .is_some_and(|(id, _)| *id == job_id)
                    {
                        self.background_compaction = Some((job_id, phase));
                    }
                } else if self
                    .background_compaction
                    .as_ref()
                    .is_some_and(|(id, _)| *id == job_id)
                {
                    self.background_compaction = None;
                }
            }
            AgentEvent::CompactStart => {
                self.push_debug_event("compact start");
                self.compacting_resume_busy = self.agent_busy;
                self.compacting = true;
                self.set_agent_busy(true);
                self.status = "compacting history".into();
            }

            AgentEvent::CompactEnd {
                before,
                after,
                summary,
                background,
                job_id,
            } => {
                if background
                    && self
                        .background_compaction
                        .as_ref()
                        .is_none_or(|(id, _)| Some(id) != job_id.as_ref())
                {
                    return;
                }
                self.push_debug_event(format!("compact end · {before} → {after}"));
                let resume_busy = self.compacting_resume_busy;
                self.compacting = false;
                self.compacting_resume_busy = false;
                if !background {
                    self.set_agent_busy(resume_busy);
                }
                self.last_turn_context_tokens = self
                    .last_turn_context_tokens
                    .max(((self.history_chars.saturating_add(3)) / 4).max(1));
                let rendered = self.pseudo_tool_display_text(&summary);
                if !rendered.trim().is_empty() {
                    let dim_prefix = self.assistant_prefix_seen;
                    self.assistant_prefix_seen = true;
                    self.queue(Line_::Assistant {
                        text: rendered,
                        dim_prefix,
                    });
                }
                self.queue(Line_::Info(format!(
                    "compacted {before} → {after} messages"
                )));
                self.status = if self.agent_busy {
                    "thinking".into()
                } else {
                    "ready".into()
                };
            }
            AgentEvent::CompactFailed { message } => {
                self.push_debug_event(format!("compact failed · {message}"));
                let resume_busy = self.compacting_resume_busy;
                self.compacting = false;
                self.compacting_resume_busy = false;
                self.set_agent_busy(resume_busy);
                self.queue(Line_::Warn(format!("compact failed: {message}")));
                self.status = if self.agent_busy {
                    "thinking".into()
                } else {
                    "ready".into()
                };
            }
            AgentEvent::Interrupted => {
                self.background_compaction = None;
                self.push_debug_event("interrupted");
                self.compacting = false;
                self.compacting_resume_busy = false;
                self.end_answer_turn();
                self.queue(Line_::Warn("interrupted".into()));
                self.set_agent_busy(false);
                self.status = "ready".into();
                self.stream_started_at = None;
                self.stream_chars = 0;
                self.discard_uncommitted_thinking();
                self.live_tools.clear();
            }
            AgentEvent::SteeringReceived { messages, preview } => {
                self.push_debug_event(format!("steering received · {messages} updates"));
                let noun = if messages == 1 { "update" } else { "updates" };
                self.status = format!("queued {messages} {noun} for next response");
                self.queue(Line_::SteeringDelivered { messages, preview });
            }
        }
    }
}

fn phase_status_text(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("[phase:")?;
    let (phase, msg) = rest.split_once(']')?;
    let phase = phase.trim();
    let msg = msg.trim();
    let phase_label = match phase {
        "probe" => "Probe",
        "scale" => "Scale",
        "discover" => "Discovery",
        "tool" | "tools" => "Tools",
        "fix" | "implement" => "Applying changes",
        "synthesize" => "Final response",
        other if !other.is_empty() => other,
        _ => "Progress",
    };
    if msg.is_empty() {
        Some(phase_label.to_string())
    } else {
        Some(format!("{phase_label}: {msg}"))
    }
}

fn objective_status_text(line: &str) -> Option<String> {
    let trimmed = line.trim_start();
    let body = trimmed
        .strip_prefix("[objective:")?
        .strip_suffix(']')?
        .trim();
    if body.is_empty() {
        return None;
    }
    if let Some((objective, checkpoints)) = body.split_once(" | checkpoints:") {
        let objective = objective.trim();
        let checkpoints = checkpoints.trim();
        if !objective.is_empty() && !checkpoints.is_empty() {
            return Some(format!(
                "Objective: {objective}\nCheckpoints: {checkpoints}"
            ));
        }
    }
    Some(format!("Objective: {body}"))
}

fn todo_text_from_line(line: &str) -> String {
    let without_mark = line
        .trim_start()
        .trim_start_matches(['✓', '►', '○'])
        .trim_start();
    without_mark
        .strip_suffix(" [in_progress]")
        .or_else(|| without_mark.strip_suffix(" [completed]"))
        .or_else(|| without_mark.strip_suffix(" [pending]"))
        .unwrap_or(without_mark)
        .trim()
        .to_string()
}

fn todo_items_from_content(content: &str) -> Option<Vec<TodoItem>> {
    let items = content
        .lines()
        .filter_map(|line| {
            let trimmed = line.trim_start();
            let status = match trimmed.chars().next()? {
                '✓' => TodoItemStatus::Completed,
                '►' => TodoItemStatus::InProgress,
                '○' => TodoItemStatus::Pending,
                _ => return None,
            };
            let text = todo_text_from_line(trimmed);
            (!text.is_empty()).then_some(TodoItem { text, status })
        })
        .collect::<Vec<_>>();
    if !items.is_empty() {
        return Some(items);
    }
    content
        .lines()
        .map(str::trim)
        .any(|line| {
            matches!(
                line,
                "(no todos — use todo_write to create a task list)"
                    | "(todo list is empty)"
                    | "0 pending, 0 in progress, 0 completed"
            )
        })
        .then(Vec::new)
}

fn todo_progress_from_items(items: &[TodoItem]) -> Option<TodoProgress> {
    if items.is_empty() {
        return None;
    }
    let completed = items
        .iter()
        .filter(|item| item.status == TodoItemStatus::Completed)
        .count();
    let in_progress = items
        .iter()
        .filter(|item| item.status == TodoItemStatus::InProgress)
        .count();
    let active = items
        .iter()
        .find(|item| item.status == TodoItemStatus::InProgress)
        .map(|item| item.text.clone());
    Some(TodoProgress {
        total: items.len(),
        completed,
        in_progress,
        active,
    })
}

#[cfg(test)]
fn todo_progress_from_content(content: &str) -> Option<TodoProgress> {
    todo_items_from_content(content).and_then(|items| todo_progress_from_items(&items))
}

fn todo_items_from_path(path: &std::path::Path) -> Option<Vec<TodoItem>> {
    let content = crate::read_utf8_regular_file_with_limit(
        path,
        crate::TODO_STATE_MAX_BYTES,
        None,
        "todo view",
    )
    .ok()?;
    let items = serde_json::from_str::<Value>(&content).ok()?;
    let items = items.as_array()?;
    Some(
        items
            .iter()
            .filter_map(|item| {
                let text = item["text"].as_str()?.trim();
                if text.is_empty() {
                    return None;
                }
                let status = match item["status"].as_str().unwrap_or("pending") {
                    "completed" => TodoItemStatus::Completed,
                    "in_progress" => TodoItemStatus::InProgress,
                    _ => TodoItemStatus::Pending,
                };
                Some(TodoItem {
                    text: text.to_string(),
                    status,
                })
            })
            .collect(),
    )
}

fn initial_todo_items(root: &std::path::Path, session_id: &str) -> Vec<TodoItem> {
    let session_path = crate::session::session_todo_path(root, session_id);
    todo_items_from_path(&session_path)
        .or_else(|| todo_items_from_path(&root.join("DEXT.todo.json")))
        .unwrap_or_default()
}

fn todo_progress_battery(progress: &TodoProgress, max_cells: usize) -> (usize, usize) {
    let cells = progress.total.min(max_cells);
    if cells == 0 || progress.completed == 0 {
        return (0, cells);
    }
    if progress.completed >= progress.total {
        return (cells, cells);
    }
    let proportional = ((progress.completed as u128 * cells as u128 + progress.total as u128 / 2)
        / progress.total as u128) as usize;
    let filled = if cells > 1 {
        proportional.clamp(1, cells - 1)
    } else {
        proportional.min(cells)
    };
    (filled, cells)
}

fn todo_progress_label(progress: &TodoProgress) -> String {
    let active = progress.active.as_deref().map(single_line_display_text);
    let active = match (progress.in_progress, active.as_deref()) {
        (0, _) => String::new(),
        (1, Some(text)) => format!(" · Active: {text}"),
        (n, Some(text)) => format!(" · Active ({n}): {text}"),
        (n, None) => format!(" · Active: {n}"),
    };
    format!("Todos {}/{}{}", progress.completed, progress.total, active)
}

fn derived_busy_status(state: &TuiState) -> String {
    if let Some((_, phase)) = &state.background_compaction {
        if phase == "waiting" {
            return "waiting for compaction".into();
        }
        if !state.agent_busy {
            return "ready · background summary".into();
        }
    }
    if state.compacting {
        return "compacting history".to_string();
    }
    if let Some(retry) = &state.retry_status {
        return retry.clone();
    }
    let running_tools: Vec<&LiveTool> = state
        .live_tools
        .iter()
        .filter(|tool| tool.running)
        .collect();
    if !running_tools.is_empty() {
        if running_tools.len() == 1 {
            return format!("running {}", running_tools[0].name);
        }
        return format!("running {} tools", running_tools.len());
    }
    if !state.streaming_text.is_empty() {
        return "responding".to_string();
    }
    if state.active_thinking.is_some() || !state.provisional_thinking.is_empty() {
        return "thinking".to_string();
    }
    state.status.clone()
}

fn format_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

fn format_agent_active_elapsed(elapsed: Duration) -> String {
    let secs = elapsed.as_secs();
    if secs >= 3600 {
        format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60)
    } else if secs >= 60 {
        format!("{}m {:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    }
}

fn agent_active_elapsed_at(state: &TuiState, now: Instant) -> Duration {
    state.agent_active_elapsed.saturating_add(
        state
            .agent_active_started_at
            .map(|started_at| now.saturating_duration_since(started_at))
            .unwrap_or_default(),
    )
}

fn agent_active_elapsed_label(state: &TuiState) -> Option<String> {
    state
        .agent_busy
        .then(|| format_agent_active_elapsed(agent_active_elapsed_at(state, Instant::now())))
}

fn live_indicator_elapsed(state: &TuiState) -> Option<String> {
    let started = state
        .live_tools
        .iter()
        .filter(|tool| tool.running)
        .filter_map(|tool| tool.started)
        .min()
        .or(state.stream_started_at);
    started.map(|started| format_elapsed(started.elapsed()))
}

fn legacy_pseudo_tool_protocol_redact_lines(text: &str) -> String {
    let mut redacted = false;
    let mut lines = Vec::new();
    for line in text.lines() {
        if text_line_looks_like_pseudo_tool_syntax(line) {
            redacted = true;
            lines.push(pseudo_tool_redaction_marker().to_string());
        } else {
            lines.push(line.to_string());
        }
    }
    if !redacted {
        return text.to_string();
    }
    let mut out = lines.join("\n");
    if text.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn pseudo_tool_protocol_text_for_context(text: &str, context_mode: ContextMode) -> String {
    if context_mode.is_frugal() {
        redact_pseudo_tool_protocol_text(text)
    } else {
        legacy_pseudo_tool_protocol_redact_lines(text)
    }
}

fn sanitize_live_indicator_detail(detail: &str, context_mode: ContextMode) -> String {
    let sanitized = sanitize_display_text(detail);
    pseudo_tool_protocol_text_for_context(&sanitized, context_mode)
}

fn live_detail_line(
    detail: String,
    color: Color,
    max_cells: usize,
    context_mode: ContextMode,
) -> Line<'static> {
    Line::from(vec![
        Span::styled("  ↳ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            clamp_chars(
                &sanitize_live_indicator_detail(&detail, context_mode),
                max_cells,
            ),
            Style::default().fg(color),
        ),
    ])
}

fn live_indicator_todo_detail(state: &TuiState, max_cells: usize) -> Option<Line<'static>> {
    let progress = state.todo_progress.as_ref()?;
    let (filled, cells) = todo_progress_battery(progress, 7);
    let label = format!("Todos {}/{} ", progress.completed, progress.total);
    let base_width = text_width(&label).saturating_add(cells);
    if base_width > max_cells {
        return Some(live_detail_line(
            todo_progress_label(progress),
            Color::Green,
            max_cells,
            state.context_mode,
        ));
    }

    let mut spans = vec![
        Span::styled("  ↳ ", Style::default().fg(Color::DarkGray)),
        Span::styled(label, Style::default().fg(Color::Green)),
        Span::styled("■".repeat(filled), Style::default().fg(Color::Green)),
        Span::styled(
            "□".repeat(cells.saturating_sub(filled)),
            Style::default().fg(Color::DarkGray),
        ),
    ];
    if let Some(active) = progress.active.as_deref() {
        let active = single_line_display_text(active);
        let suffix = if progress.in_progress > 1 {
            format!(" · Active ({}): {active}", progress.in_progress)
        } else {
            format!(" · Active: {active}")
        };
        let suffix =
            single_line_display_text(&sanitize_live_indicator_detail(&suffix, state.context_mode));
        let remaining = max_cells.saturating_sub(base_width);
        if remaining > 0 {
            spans.push(Span::styled(
                clamp_chars(&suffix, remaining),
                Style::default().fg(Color::DarkGray),
            ));
        }
    }
    Some(Line::from(spans))
}

fn live_indicator_detail(state: &TuiState, width: u16) -> Vec<Line<'static>> {
    if width == 0 || state.pending_perm.is_some() || state.pending_local_auth.is_some() {
        return Vec::new();
    }
    let max_cells = width.saturating_sub(4) as usize;
    if !state.streaming_text.is_empty() {
        if let Some(active) = state.active_answer.as_ref() {
            if let Some((cached_width, rows)) = active.live_cache.borrow().as_ref()
                && *cached_width == width
            {
                return rows.clone();
            }
            let tail = active
                .visible
                .get(active.sealed_bytes..)
                .unwrap_or_default();
            let omitted = tail.len() > 32 * 1024;
            let tail = if omitted {
                let mut start = tail.len() - 32 * 1024;
                while !tail.is_char_boundary(start) {
                    start += 1;
                }
                &tail[start..]
            } else {
                tail
            };
            if !tail.trim().is_empty() {
                let mut lines = Vec::new();
                if omitted {
                    lines.push(Line::from(Span::styled(
                        "│ … earlier content remains in the active block",
                        Style::default().fg(Color::DarkGray),
                    )));
                }
                let content_width = width.saturating_sub(2).max(1);
                let body = collect_wrapped_tail(
                    &answer_live_markdown_text(tail, content_width),
                    content_width,
                    if omitted {
                        0
                    } else {
                        active.progressive_rows.len()
                    },
                    7,
                );
                if !active.started && !omitted {
                    push_answer_part(&mut lines, "", true, false, active.dim_prefix, width);
                }
                push_prefixed_text(
                    &mut lines,
                    Text::from(body),
                    "│ ",
                    Style::default().fg(Color::DarkGray),
                    width,
                );
                if lines.len() > 8 {
                    let start = lines.len() - 7;
                    let mut capped = vec![Line::from(Span::styled(
                        "│ …",
                        Style::default().fg(Color::DarkGray),
                    ))];
                    capped.extend(lines.drain(start..));
                    lines = capped;
                }
                *active.live_cache.borrow_mut() = Some((width, lines.clone()));
                return lines;
            }
            return Vec::new();
        }
        let rendered_text =
            pseudo_tool_protocol_text_for_context(&state.streaming_text, state.context_mode);
        let tail = rendered_text
            .lines()
            .last()
            .unwrap_or(rendered_text.as_str())
            .trim();
        if !tail.is_empty() {
            return vec![Line::from(vec![
                Span::styled("  ▸ ", Style::default().fg(Color::Blue)),
                Span::styled(
                    clamp_chars(
                        &sanitize_live_indicator_detail(tail, state.context_mode),
                        max_cells,
                    ),
                    Style::default(),
                ),
            ])];
        }
    }
    let running_tools: Vec<&LiveTool> = state
        .live_tools
        .iter()
        .filter(|tool| tool.running)
        .collect();
    if let Some((phase, started)) = running_tools.iter().find_map(|tool| tool.phase.as_ref()) {
        return vec![live_detail_line(
            format!("{phase} · {}", format_elapsed(started.elapsed())),
            Color::Reset,
            max_cells,
            state.context_mode,
        )];
    }
    if let Some(tool) = running_tools.iter().find(|tool| !tool.summary.is_empty()) {
        let mut detail = tool.summary.clone();
        if tool.name == "bash"
            && state
                .backend_outputs
                .iter()
                .any(|output| output.call_id == tool.call_id)
        {
            detail.push_str(" · Ctrl+B backend");
        }
        return vec![live_detail_line(
            detail,
            Color::Reset,
            max_cells,
            state.context_mode,
        )];
    }
    if state.verbose
        && let Some(active) = state.active_thinking.as_ref()
        && active.handoff.as_ref().is_none_or(|handoff| {
            handoff
                .boundaries
                .last()
                .is_none_or(|boundary| active.completed_lines >= boundary.lines)
        })
    {
        let units = active.open_units();
        if !units.is_empty() {
            return units
                .into_iter()
                .flat_map(|unit| render_thinking_unit(&unit.text, unit.section_start, width))
                .collect();
        }
    }
    live_indicator_todo_detail(state, max_cells)
        .into_iter()
        .collect()
}

fn display_busy_status(status: String) -> String {
    match status.as_str() {
        "thinking" => "Thinking".to_string(),
        "responding" => "Responding".to_string(),
        s if s.starts_with("running ") => format!("Running {}", s.trim_start_matches("running ")),
        s if s.starts_with("retry ") => "Waiting to retry".to_string(),
        s if s.starts_with("compacting") => "Summarizing".to_string(),
        _ => status,
    }
}

fn context_usage(state: &TuiState) -> Option<(u64, u64, u64, Color)> {
    let window = if state.context_window_tokens > 0 {
        state.context_window_tokens
    } else {
        model_context_window(&state.model)
    };
    if window == 0 {
        return None;
    }
    let ctx_used = if state.last_turn_context_tokens > 0 {
        state.last_turn_context_tokens
    } else if state.history_chars > 0 {
        (state.history_chars / 4).max(1)
    } else {
        0
    };
    let pct = ((ctx_used as f64 / window as f64) * 100.0)
        .clamp(0.0, 100.0)
        .round() as u64;
    let color = if pct >= 90 {
        Color::Red
    } else if pct >= 70 {
        Color::Yellow
    } else {
        Color::Cyan
    };
    Some((ctx_used, window, pct, color))
}

fn context_bar(pct: u64, cells: usize) -> String {
    let filled = (((pct.min(100) as usize) * cells + 50) / 100).min(cells);
    format!(
        "{}{}",
        "█".repeat(filled),
        "░".repeat(cells.saturating_sub(filled))
    )
}

fn status_spans(state: &TuiState) -> Vec<Span<'_>> {
    let (marker, marker_color) = if state.agent_busy {
        let c = SPINNER_FRAMES[(state.frame_count % SPINNER_FRAMES.len() as u64) as usize];
        (format!("{c} "), Color::Yellow)
    } else {
        ("● ".to_string(), Color::Green)
    };
    let mut spans = vec![Span::styled(marker, Style::default().fg(marker_color))];

    spans.push(Span::styled(
        home_tilde(&state.sandbox),
        Style::default().fg(Color::Green),
    ));

    if let Some(branch) = &state.git_branch {
        let branch = match branch.as_str() {
            "main" => "Main",
            "main (dirty)" => "Main (dirty)",
            other => other,
        };
        spans.push(Span::styled(" | ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            format!("Branch({})", clamp_chars(branch, 28)),
            Style::default().fg(Color::Magenta),
        ));
    }

    let model_label = status_model_label(&state.model);
    spans.push(Span::styled(" │ ", Style::default().fg(Color::DarkGray)));
    spans.push(Span::styled(model_label, Style::default().fg(Color::Cyan)));
    spans.push(Span::raw(" "));
    spans.push(Span::styled(
        state.thinking_effort.as_str().to_string(),
        Style::default().fg(Color::Magenta),
    ));
    if state.reasoning_mode == ReasoningMode::Pro {
        spans.push(Span::styled(
            "/pro",
            Style::default().fg(Color::LightMagenta),
        ));
    }

    match state.approval_profile {
        ApprovalProfile::Ask | ApprovalProfile::Always => {}
        profile => {
            spans.push(Span::styled(
                " │ approval: ",
                Style::default().fg(Color::DarkGray),
            ));
            spans.push(Span::styled(
                profile.as_str().to_string(),
                Style::default().fg(Color::Yellow),
            ));
        }
    }

    if let Some((_, _, pct, color)) = context_usage(state) {
        spans.push(Span::styled(
            " │ Ctx ",
            Style::default().fg(Color::DarkGray),
        ));
        spans.push(Span::styled("[", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(
            context_bar(pct, CONTEXT_BAR_CELLS),
            Style::default().fg(color),
        ));
        spans.push(Span::styled("] ", Style::default().fg(Color::DarkGray)));
        spans.push(Span::styled(format!("{pct}%"), Style::default().fg(color)));
    }

    if state.show_status_details {
        spans.push(Span::styled(
            " │ details",
            Style::default().fg(Color::DarkGray),
        ));
    }
    if state.show_inspector {
        spans.push(Span::styled(
            " │ inspector",
            Style::default().fg(Color::Yellow),
        ));
    }

    spans
}

fn status_detail_spans(state: &TuiState) -> Vec<Span<'_>> {
    let usage = &state.usage;
    let mut spans = vec![Span::styled(
        "Tokens: ",
        Style::default().fg(Color::DarkGray),
    )];
    let detail = if usage.cached_input_tokens() > 0 {
        format!(
            "input {} (new {} · cache r {} w {}) · out {} · ${:.4}",
            format_count(usage.total_input_tokens()),
            format_count(usage.actual_input_tokens()),
            format_count(usage.cache_read),
            format_count(usage.cache_create),
            format_count(usage.output),
            usage.estimated_cost_usd(),
        )
    } else {
        format!(
            "input {} · out {} · ${:.4}",
            format_count(usage.total_input_tokens()),
            format_count(usage.output),
            usage.estimated_cost_usd(),
        )
    };
    spans.push(Span::styled(detail, Style::default().fg(Color::Gray)));

    if let Some((ctx_used, window, pct, color)) = context_usage(state) {
        spans.push(Span::styled(
            " · ctx ",
            Style::default().fg(Color::DarkGray),
        ));
        spans.push(Span::styled(
            format!(
                "{}/{} ({pct}%)",
                format_count(ctx_used),
                format_count(window)
            ),
            Style::default().fg(color),
        ));
    }

    let ext = state.external_telemetry;
    let ext_total = ext.dedupe_hits
        + ext.similarity_blocks
        + ext.circuit_breaker_trips
        + ext.partial_delivery_hints
        + ext.http_retries
        + ext.empty_tool_call_hints;
    if ext_total > 0 {
        spans.push(Span::styled(
            " · ext",
            Style::default().fg(Color::LightBlue),
        ));
        let counters = [
            (ext.dedupe_hits, "d", Color::Cyan),
            (ext.circuit_breaker_trips, "cb", Color::Yellow),
            (ext.similarity_blocks, "sg", Color::Magenta),
            (ext.partial_delivery_hints, "ph", Color::Green),
            (ext.http_retries, "rt", Color::DarkGray),
            (ext.empty_tool_call_hints, "et", Color::Red),
        ];
        for (value, label, color) in counters {
            if value > 0 {
                spans.push(Span::raw(" "));
                spans.push(Span::styled(
                    format!("{label}{value}"),
                    Style::default().fg(color),
                ));
            }
        }
    }

    if !state.auth_source.is_empty() {
        spans.push(Span::styled(
            " · auth ",
            Style::default().fg(Color::DarkGray),
        ));
        spans.push(Span::styled(
            state.auth_source.clone(),
            Style::default().fg(Color::DarkGray),
        ));
    }

    spans
}

fn status_model_label(model: &str) -> String {
    if let Some(rest) = model.strip_prefix("gpt-") {
        format!("GPT-{rest}")
    } else if let Some(rest) = model.strip_prefix("glm-") {
        format!("GLM-{rest}")
    } else {
        model.to_string()
    }
}

fn home_tilde_with_home(path: &str, home: &str) -> String {
    if home.is_empty() {
        return path.to_string();
    }
    let norm_path = path.replace('\\', "/");
    let norm_home = home.replace('\\', "/").trim_end_matches('/').to_string();
    let Some(rest) = norm_path.strip_prefix(&norm_home) else {
        return path.to_string();
    };
    if !rest.is_empty() && !rest.starts_with('/') {
        return path.to_string();
    }
    format!("~{rest}")
}

fn home_tilde(path: &str) -> String {
    #[cfg(windows)]
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_default();
    #[cfg(not(windows))]
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_default();
    home_tilde_with_home(path, &home)
}

fn format_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn content_has_more_than_preview(s: &str) -> bool {
    s.lines().count() > COLLAPSED_PREVIEW_LINES
}

fn turn_tool_summary(counts: &HashMap<String, usize>) -> Option<(usize, String)> {
    let total = counts.values().copied().sum::<usize>();
    if total == 0 {
        return None;
    }

    let categories: &[(&[&str], &str, &str)] = &[
        (&["read_file", "read_symbol", "read_image"], "read", "reads"),
        (&["rg", "fzf"], "search", "searches"),
        (&["fd"], "find", "finds"),
        (&["edit_file", "multi_edit"], "edit", "edits"),
        (&["bash"], "command", "commands"),
        (&["write_file"], "write", "writes"),
        (
            &["git_diff", "git_status", "git_log", "git_commit"],
            "git op",
            "git ops",
        ),
        (&["todo_read", "todo_write"], "todo op", "todo ops"),
        (&["jq", "awk", "csvkit"], "data op", "data ops"),
        (&["http"], "request", "requests"),
    ];

    let mut accounted = 0usize;
    let mut parts = Vec::new();
    for (tools, singular, plural) in categories {
        let count = tools
            .iter()
            .filter_map(|tool| counts.get(*tool))
            .copied()
            .sum::<usize>();
        if count > 0 {
            accounted = accounted.saturating_add(count);
            parts.push(format!(
                "{count} {}",
                if count == 1 { *singular } else { *plural }
            ));
        }
    }

    let other = total.saturating_sub(accounted);
    if other > 0 {
        parts.push(format!(
            "{other} other call{}",
            if other == 1 { "" } else { "s" }
        ));
    }

    Some((total, parts.join(", ")))
}

fn format_duration(secs: u64) -> String {
    if secs >= 60 {
        let m = secs / 60;
        let s = secs % 60;
        if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m{s:02}s")
        }
    } else {
        format!("{secs}s")
    }
}

fn tool_summary_body<'a>(name: &str, summary: &'a str) -> &'a str {
    summary
        .strip_prefix(&format!("{name}: "))
        .unwrap_or(summary)
}

fn permission_command_text(name: &str, input: &Value) -> String {
    match name {
        "bash" => input["command"]
            .as_str()
            .unwrap_or("?")
            .trim_end()
            .to_string(),
        "write_file" => {
            let path = input["path"].as_str().unwrap_or("?");
            let bytes = input["content"].as_str().map(|s| s.len()).unwrap_or(0);
            format!("{path} ({bytes} bytes)")
        }
        "edit_file" => input["path"].as_str().unwrap_or("?").to_string(),
        "multi_edit" => {
            let path = input["path"].as_str().unwrap_or("?");
            let edits = input["edits"].as_array().map(|a| a.len()).unwrap_or(0);
            format!("{path} ({edits} edits)")
        }
        "git_commit" => {
            let message = clamp_chars(input["message"].as_str().unwrap_or("?").trim(), 90);
            let paths = input["paths"].as_array().map(|a| a.len()).unwrap_or(0);
            if paths > 0 {
                format!(
                    "message: {message} · {paths} path{}",
                    if paths == 1 { "" } else { "s" }
                )
            } else {
                format!("message: {message}")
            }
        }
        "todo_write" => {
            let count = input["todos"].as_array().map(|a| a.len()).unwrap_or(0);
            format!("{count} todo entr{}", if count == 1 { "y" } else { "ies" })
        }
        _ => {
            let summary = summarize_call(name, input);
            tool_summary_body(name, &summary).to_string()
        }
    }
}

fn permission_audit_label(name: &str, input: &Value) -> String {
    let collapsed = permission_command_text(name, input)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    clamp_chars(&collapsed, 120)
}

fn wrap_plain_visual(text: &str, max_cols: usize) -> Vec<String> {
    wrap_input_visual(&sanitize_display_text(text), text.len(), max_cols.max(1)).0
}

fn wrap_plain_words_visual(text: &str, max_cols: usize) -> Vec<String> {
    let max_cols = max_cols.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;

    for word in text.split_whitespace() {
        let mut rest = word.to_string();
        while !rest.is_empty() {
            let rest_width = text_width(&rest);
            if current_width == 0 {
                if rest_width <= max_cols {
                    current_width = rest_width;
                    current = rest;
                    break;
                }
                let (chunk, tail) = split_display_cells(&rest, max_cols);
                if !chunk.is_empty() {
                    lines.push(chunk);
                }
                rest = tail;
            } else if current_width + 1 + rest_width <= max_cols {
                current.push(' ');
                current.push_str(&rest);
                current_width += 1 + rest_width;
                break;
            } else {
                lines.push(std::mem::take(&mut current));
                current_width = 0;
            }
        }
    }

    if !current.is_empty() {
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

fn permission_prompt_text(
    tool: &str,
    command: &str,
    risk: crate::tool_policy::CommandRisk,
    width: u16,
) -> Text<'static> {
    let tier = PermissionTier::from_risk(risk);
    let accent = tier.accent();
    let prefix_style = Style::default().fg(accent).add_modifier(Modifier::BOLD);
    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut push_line = |body: String, style: Style| {
        let prefix = if width >= 3 { "▌ " } else { "" };
        let text_width = usize::from(width).saturating_sub(text_width(prefix)).max(1);
        let wrapped = wrap_plain_visual(&body, text_width);
        for row in wrapped {
            lines.push(Line::from(vec![
                Span::styled(prefix.to_string(), prefix_style),
                Span::styled(row, style),
            ]));
        }
    };

    push_line(
        format!("ask {tool} · risk={} · {command}", risk.label()),
        Style::default().fg(accent).add_modifier(Modifier::BOLD),
    );
    push_line(
        "[y] once   [a] always   [n] deny".to_string(),
        Style::default().fg(Color::DarkGray),
    );
    Text::from(lines)
}

fn extract_path_from_summary(summary: &str) -> Option<String> {
    let after_colon = summary.split_once(": ").map(|(_, r)| r).unwrap_or(summary);
    let path_part = after_colon
        .split_once(" (")
        .map(|(p, _)| p)
        .unwrap_or(after_colon);
    let trimmed = path_part.trim();
    if trimmed.is_empty() || trimmed == "?" {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn short_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    if let Some(idx) = normalized.rfind("/src/") {
        normalized[idx + 1..].to_string()
    } else if let Some(slash) = normalized.rfind('/') {
        normalized[slash + 1..].to_string()
    } else {
        normalized
    }
}

fn display_read_file_path(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    if let Some(idx) = normalized.find("src/") {
        normalized[idx..].to_string()
    } else {
        short_path(path)
    }
}

fn count_diff_stats(content: &str) -> (usize, usize) {
    let mut added = 0usize;
    let mut removed = 0usize;
    for line in content.lines() {
        let stripped = strip_line_numbers(line);
        if stripped.starts_with('+') && !stripped.starts_with("+++") {
            added += 1;
        } else if stripped.starts_with('-') && !stripped.starts_with("---") {
            removed += 1;
        }
    }
    (added, removed)
}

fn extract_hunk_function_names(content: &str) -> Vec<String> {
    let mut names = Vec::new();
    for line in content.lines() {
        let stripped = strip_line_numbers(line);
        if stripped.starts_with("@@")
            && let Some(func) = stripped.rfind("@@ ").and_then(|at| {
                let rest = &stripped[at + 3..].trim();
                if rest.is_empty() {
                    None
                } else {
                    Some(rest.to_string())
                }
            })
            && names.len() < 3
            && !names.contains(&func)
        {
            names.push(func);
        }
    }
    names
}

/// Return the target key used to match consecutive tool calls for grouping.
/// For read_file: the path. For bash: the first few words of the command.
/// For search tools: the pattern.
fn tool_target_key(name: &str, summary: &str) -> Option<String> {
    let prefix = format!("{name}: ");
    let body = summary.strip_prefix(&prefix).unwrap_or(summary);

    if matches!(name, "bash" | "http") {
        for token in body.split_whitespace() {
            let t = token.trim_matches('"').trim_matches('\'').trim_matches(',');
            let rest = t
                .strip_prefix("https://")
                .or_else(|| t.strip_prefix("http://"));
            if let Some(rest) = rest {
                let host = rest
                    .split('/')
                    .next()
                    .unwrap_or("?")
                    .trim()
                    .to_ascii_lowercase();
                if !host.is_empty() {
                    return Some(format!("host:{host}"));
                }
            }
        }
    }

    let head = match body.split_once(" (") {
        Some((h, _)) => h,
        None => body,
    };
    let trimmed = head.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn mark_retry_cycles(items: &mut [Line_]) {
    let mut failed_cmd_summary: Option<String> = None;
    let mut files_in_error: Vec<String> = Vec::new();
    let mut i = 0;
    while i < items.len() {
        if let Line_::Tool {
            name,
            ok,
            content,
            summary,
            dim,
            ..
        } = &mut items[i]
        {
            if *name == "bash" && *ok == Some(false) && !content.is_empty() {
                failed_cmd_summary = Some(summary.clone());
                files_in_error = content
                    .lines()
                    .filter_map(|l| {
                        let s = l.trim();
                        if (s.contains("error") || s.contains("→"))
                            && let Some(col) = s.find("src/")
                        {
                            let path: String = s[col..].split(':').next().unwrap_or("").to_string();
                            if !path.is_empty() && !files_in_error.contains(&path) {
                                return Some(path);
                            }
                        }
                        None
                    })
                    .take(10)
                    .collect();
                i += 1;
                continue;
            }
            if let Some(ref failed_cmd) = failed_cmd_summary {
                let is_edit_to_failed_file =
                    matches!(name.as_str(), "write_file" | "edit_file" | "multi_edit")
                        && files_in_error.iter().any(|f| summary.contains(f));
                let is_same_command = *name == "bash"
                    && summary.contains(failed_cmd.split_once(": ").map(|(_, c)| c).unwrap_or(""));
                if is_edit_to_failed_file || is_same_command {
                    *dim = true;
                }
                if is_same_command {
                    failed_cmd_summary = None;
                    files_in_error.clear();
                }
            }
        }
        i += 1;
    }
}

fn grouped_tool_summary(
    name: &str,
    ok: Option<bool>,
    group_count: usize,
    group_lines: usize,
    group_chunks: &[ToolChunk],
) -> String {
    let is_read = matches!(name, "read_file" | "rg" | "fd");
    let is_edit = matches!(name, "write_file" | "edit_file" | "multi_edit");

    let paths: Vec<String> = group_chunks
        .iter()
        .filter_map(|c| extract_path_from_summary(&c.summary))
        .map(|p| {
            if name == "read_file" {
                display_read_file_path(&p)
            } else {
                short_path(&p)
            }
        })
        .collect();
    let unique_paths: Vec<&str> = {
        let mut seen: Vec<&str> = vec![];
        for p in &paths {
            if !seen.contains(&p.as_str()) {
                seen.push(p.as_str());
            }
        }
        seen
    };

    let path_suffix = if unique_paths.len() <= 3 && !unique_paths.is_empty() {
        format!(" on {}", unique_paths.join(", "))
    } else if !unique_paths.is_empty() {
        format!(" on {} +{} more", unique_paths[0], unique_paths.len() - 1)
    } else {
        String::new()
    };

    if name == "bash" && ok == Some(false) {
        format!("× {group_count} {path_suffix}")
    } else if is_edit && ok == Some(true) {
        let (added, removed) = group_chunks.iter().fold((0usize, 0usize), |(a, r), c| {
            let (ca, cr) = count_diff_stats(&c.content);
            (a + ca, r + cr)
        });
        format!("× {group_count}{path_suffix}  (+{added} −{removed})")
    } else if name == "read_file" && ok == Some(true) {
        let target = if unique_paths.len() == 1 {
            unique_paths[0].to_string()
        } else if !unique_paths.is_empty() {
            format!("{} +{} more", unique_paths[0], unique_paths.len() - 1)
        } else {
            "files".to_string()
        };
        let range = read_file_line_span(group_chunks)
            .map(|(start, end)| format!(", lines {start}-{end}"))
            .unwrap_or_default();
        let coverage = read_file_coverage_hint(group_chunks)
            .map(|pct| format!(", ~{pct}% span"))
            .unwrap_or_default();
        format!("{target} ({group_count} reads, {group_lines} lines inspected{range}{coverage})")
    } else if is_read && ok == Some(true) {
        format!("× {group_count}{path_suffix}  ({group_lines} lines inspected)")
    } else if ok == Some(true) {
        format!("× {group_count}{path_suffix}  ({group_lines} lines total)")
    } else {
        format!("× {group_count} {path_suffix}")
    }
}

fn read_file_line_span(group_chunks: &[ToolChunk]) -> Option<(usize, usize)> {
    let mut start: Option<usize> = None;
    let mut end: Option<usize> = None;
    for chunk in group_chunks {
        for raw in chunk.content.lines() {
            let Some(tab) = raw.find('\t') else {
                continue;
            };
            let Ok(line_no) = raw[..tab].parse::<usize>() else {
                continue;
            };
            start = Some(start.map_or(line_no, |current| current.min(line_no)));
            end = Some(end.map_or(line_no, |current| current.max(line_no)));
        }
    }
    start.zip(end)
}

fn read_file_coverage_hint(group_chunks: &[ToolChunk]) -> Option<usize> {
    let (start, end) = read_file_line_span(group_chunks)?;
    if start == 0 || end < start {
        return None;
    }
    let inspected = group_chunks
        .iter()
        .map(|chunk| chunk.content.lines().count())
        .sum::<usize>();
    let span = end.saturating_sub(start).saturating_add(1);
    if span == 0 || inspected < 20 {
        return None;
    }
    Some(
        ((inspected as f64 / span as f64) * 100.0)
            .clamp(1.0, 100.0)
            .round() as usize,
    )
}

fn set_tool_density_ranks(items: &mut [Line_], start_rank: usize) -> usize {
    let mut rank = start_rank;
    for item in items {
        if let Line_::Tool {
            group_count,
            density_rank,
            ..
        } = item
        {
            rank = rank.saturating_add(1);
            *density_rank = rank;
            rank = rank.saturating_add(group_count.saturating_sub(1));
        }
    }
    rank
}

fn merge_consecutive_tools(items: Vec<Line_>) -> Vec<Line_> {
    let mut out: Vec<Line_> = Vec::with_capacity(items.len());
    for item in items {
        let Line_::Tool { .. } = &item else {
            out.push(item);
            continue;
        };
        let last = out.last_mut();
        let Some(Line_::Tool {
            call_tag: _lcall_tag,
            name: ln,
            summary: ls,
            ok: lok,
            content: lcontent,
            group_count,
            group_lines,
            group_chunks,
            duration_secs: l_duration,
            denied: l_denied,
            dim: l_dim,
            density_rank: _l_density_rank,
            expanded: l_expanded,
        }) = last
        else {
            out.push(item);
            continue;
        };
        let Line_::Tool {
            call_tag,
            name,
            summary,
            ok,
            content,
            group_count: new_count,
            group_chunks: new_chunks,
            group_lines: new_lines,
            duration_secs: new_duration,
            denied: new_denied,
            dim: new_dim,
            density_rank: new_density_rank,
            expanded: new_expanded,
        } = item
        else {
            unreachable!()
        };
        let same_target = ln == &name
            && tool_target_key(ln, ls).as_deref() == tool_target_key(&name, &summary).as_deref();
        let failed_bash_chain =
            name == "bash" && *lok == Some(false) && ok == Some(false) && ln == &name;
        if !(failed_bash_chain || same_target && *lok == ok) {
            out.push(Line_::Tool {
                call_tag,
                name,
                summary,
                ok,
                content,
                group_count: new_count,
                group_lines: new_lines,
                group_chunks: new_chunks,
                duration_secs: new_duration,
                denied: new_denied,
                dim: new_dim,
                density_rank: new_density_rank,
                expanded: new_expanded,
            });
            continue;
        }
        *l_expanded = false;
        *l_duration = l_duration.saturating_add(new_duration);
        *l_denied = *l_denied || new_denied;
        *l_dim = *l_dim || new_dim;
        *group_count = group_count.saturating_add(new_count);
        *group_lines = group_lines.saturating_add(new_lines);
        group_chunks.extend(new_chunks);
        *ls = grouped_tool_summary(ln, *lok, *group_count, *group_lines, group_chunks);
        // Keep the first chunk as the preview content; expansion shows all.
        let _ = lcontent;
    }
    out
}

fn strip_line_numbers(line: &str) -> &str {
    // read_file emits "<lineno>\t<content>"; render without the prefix so previews look like code.
    if let Some(tab) = line.find('\t') {
        let head = &line[..tab];
        if !head.is_empty() && head.chars().all(|c| c.is_ascii_digit()) {
            return &line[tab + 1..];
        }
    }
    line
}

fn strip_content_line_numbers(content: &str) -> String {
    let sanitized = sanitize_display_text(content);
    let mut out = String::new();
    for (idx, raw) in sanitized.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(strip_line_numbers(raw));
    }
    if sanitized.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn is_markdown_ordered_list(line: &str) -> bool {
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 {
        return false;
    }
    matches!(line[digits..].chars().next(), Some('.') | Some(')'))
        && line[digits + 1..].starts_with(' ')
}

fn looks_like_markdownish_tool_content(_name: &str, content: &str) -> bool {
    let mut markers = 0usize;
    let mut saw_heading = false;
    let mut saw_list = false;
    let mut saw_table_sep = false;
    for raw in content.lines().take(64) {
        let line = strip_line_numbers(raw).trim_start();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("```") || line.starts_with("~~~") {
            return true;
        }
        if is_table_separator_line(line) {
            saw_table_sep = true;
            markers += 1;
            continue;
        }
        let heading_marks = line.chars().take_while(|&c| c == '#').count();
        if heading_marks > 0 && line[heading_marks..].starts_with(' ') {
            saw_heading = true;
            markers += 1;
            continue;
        }
        if line.starts_with("- ")
            || line.starts_with("* ")
            || line.starts_with("+ ")
            || line.starts_with("> ")
            || is_markdown_ordered_list(line)
        {
            saw_list = true;
            markers += 1;
        }
    }

    (saw_heading && saw_list) || markers >= 2 || saw_table_sep
}

fn line_cache_key(item: &Line_) -> u64 {
    let mut hasher = DefaultHasher::new();
    item.hash(&mut hasher);
    hasher.finish()
}

fn collect_diff_preview_lines(content: &str) -> Vec<String> {
    let mut picked = Vec::new();
    for raw in content.lines() {
        let text = strip_line_numbers(raw);
        if text.starts_with("diff --git")
            || text.starts_with("index ")
            || text.starts_with("+++")
            || text.starts_with("---")
        {
            continue;
        }
        if text.starts_with("@@")
            || (text.starts_with('+') && !text.starts_with("+++"))
            || (text.starts_with('-') && !text.starts_with("---"))
        {
            picked.push(text.to_string());
        }
    }
    if picked.is_empty() {
        content
            .lines()
            .map(strip_line_numbers)
            .take(COLLAPSED_PREVIEW_LINES)
            .map(ToString::to_string)
            .collect()
    } else {
        picked
    }
}

fn push_diff_preview(
    lines: &mut Vec<Line<'static>>,
    content: &str,
    max_lines: usize,
    width: u16,
) -> usize {
    let preview_lines = collect_diff_preview_lines(content);
    let take = preview_lines.len().min(max_lines);
    for text in preview_lines.iter().take(take) {
        let style = if text.starts_with('+') && !text.starts_with("+++") {
            Style::default().fg(Color::Green)
        } else if text.starts_with('-') && !text.starts_with("---") {
            Style::default().fg(Color::Red)
        } else if text.starts_with("@@") {
            Style::default().fg(Color::Cyan)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        push_prefixed_wrapped_line(
            lines,
            "│ ",
            Style::default().fg(Color::DarkGray),
            text,
            style,
            width,
        );
    }
    preview_lines.len().saturating_sub(take)
}

fn ansi_escape_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start.saturating_add(1);
    if i >= bytes.len() {
        return i;
    }
    match bytes[i] {
        b'[' => {
            i += 1;
            while i < bytes.len() {
                let byte = bytes[i];
                i += 1;
                if (0x40..=0x7e).contains(&byte) {
                    break;
                }
            }
        }
        b']' | b'P' | b'^' | b'_' => {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == 0x07 {
                    return i + 1;
                }
                if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                    return i + 2;
                }
                i += 1;
            }
        }
        _ => {}
    }
    i.min(bytes.len())
}

fn strip_ansi_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i = ansi_escape_end(bytes, i);
            continue;
        }
        if let Some(ch) = text[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

/// Parse basic ANSI SGR codes into ratatui spans. Recognizes bold (`1`),
/// dim/faint (`2`), and foreground colors (`30`-`37`, esp. cyan `36`). Unset
/// attributes use `Color::Reset`. Lines with no escapes produce a single plain
/// span. This lets ANSI-styled list output render correctly in the TUI.
fn ansi_to_spans(text: &str) -> Vec<Span<'static>> {
    let bytes = text.as_bytes();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut buf = String::new();
    let mut style = Style::default();
    let mut i = 0usize;

    macro_rules! flush {
        () => {
            if !buf.is_empty() {
                let sanitized = sanitize_display_text(&buf);
                if !sanitized.is_empty() {
                    spans.push(Span::styled(sanitized, style));
                }
                buf.clear();
            }
        };
    }

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                flush!();
                i += 2;
                let start = i;
                while i < bytes.len() && !((0x40..=0x7e).contains(&bytes[i])) {
                    i += 1;
                }
                if i < bytes.len() && bytes[i] == b'm' {
                    let params = &text[start..i];
                    for param in params.split(';') {
                        match param.trim() {
                            "" | "0" => style = Style::default(),
                            "1" => style = style.add_modifier(Modifier::BOLD),
                            "2" => style = style.add_modifier(Modifier::DIM),
                            "30" => style = style.fg(Color::Black),
                            "31" => style = style.fg(Color::Red),
                            "32" => style = style.fg(Color::Green),
                            "33" => style = style.fg(Color::Yellow),
                            "34" => style = style.fg(Color::Blue),
                            "35" => style = style.fg(Color::Magenta),
                            "36" => style = style.fg(Color::Cyan),
                            "37" => style = style.fg(Color::Gray),
                            "90" => style = style.fg(Color::DarkGray),
                            _ => {}
                        }
                    }
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else {
                i = ansi_escape_end(bytes, i);
            }
        } else {
            let ch = text[i..].chars().next().unwrap_or('\0');
            buf.push(ch);
            i += ch.len_utf8();
        }
    }
    flush!();
    if spans.is_empty() {
        spans.push(Span::raw(sanitize_display_text(&strip_ansi_escapes(text))));
    }
    spans
}

/// True when text contains ANSI CSI escape sequences.
fn has_ansi(text: &str) -> bool {
    text.as_bytes().windows(2).any(|w| w == b"\x1b[")
}

fn is_bidi_format_control(ch: char) -> bool {
    matches!(
        ch,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    )
}

fn normalize_display_line_breaks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() != Some(&'\n') {
                    out.push('\n');
                }
            }
            '\n' | '\u{2028}' | '\u{2029}' => out.push('\n'),
            _ => out.push(ch),
        }
    }
    out
}

fn sanitize_display_text(text: &str) -> String {
    let text = strip_ansi_escapes(text);
    let text = normalize_display_line_breaks(&text);
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' | '\t' => out.push(ch),
            _ if ch.is_control() || is_bidi_format_control(ch) => {}
            _ => out.push(ch),
        }
    }
    out
}

fn single_line_display_text(text: &str) -> String {
    sanitize_display_text(text)
        .chars()
        .map(|ch| {
            if matches!(ch, '\n' | '\r' | '\t') {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

/// A single base char plus any trailing zero-width continuation chars (VS16,
/// ZWJ, combining marks). Terminal display width is measured on the whole slice
/// via `UnicodeWidthStr`, which is correct for every multi-codepoint symbol
/// class — unlike per-char `UnicodeWidthChar::width`, which misses sequences
/// like `⚙️` (⚙=1 + VS16) and would split a cluster across a clip boundary.
#[derive(Debug)]
pub(crate) struct DisplayCluster {
    pub byte_start: usize,
    pub byte_len: usize,
    pub width: usize,
}

pub(crate) fn display_clusters(s: &str) -> Vec<DisplayCluster> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    let mut prev_was_zwj = false;
    let mut ri_run = 0u32;
    for (i, ch) in s.char_indices() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        let is_zwj = ch == '\u{200D}';
        let is_ri = ('\u{1F1E6}'..='\u{1F1FF}').contains(&ch);
        // This char continues the cluster at `start` when it is a zero-width
        // continuation (combining mark / VS16 / ZWJ), a base char extending a
        // ZWJ sequence (👨‍👩‍👧), or the second regional indicator of a flag pair.
        let continues = start.is_some()
            && !ch.is_control()
            && (w == 0 || prev_was_zwj || (is_ri && ri_run % 2 == 1));
        if !continues {
            if let Some(bs) = start.take() {
                let slice = &s[bs..i];
                out.push(DisplayCluster {
                    byte_start: bs,
                    byte_len: i - bs,
                    width: unicode_width::UnicodeWidthStr::width(slice),
                });
            }
            start = Some(i);
        }
        ri_run = if is_ri { ri_run + 1 } else { 0 };
        prev_was_zwj = is_zwj;
    }
    if let Some(bs) = start {
        let slice = &s[bs..];
        out.push(DisplayCluster {
            byte_start: bs,
            byte_len: slice.len(),
            width: unicode_width::UnicodeWidthStr::width(slice),
        });
    }
    out
}

fn clamp_chars(s: &str, max_cells: usize) -> String {
    clamp_chars_plain(s, max_cells)
}

fn clamp_chars_plain(s: &str, max_cells: usize) -> String {
    if max_cells == 0 {
        return String::new();
    }
    let clusters = display_clusters(s);
    let mut cells = 0usize;
    let mut byte_end = 0usize;
    for c in &clusters {
        if cells + c.width > max_cells {
            break;
        }
        cells += c.width;
        byte_end = c.byte_start + c.byte_len;
    }
    if byte_end >= s.len() {
        return s.to_string();
    }
    if max_cells == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut truncated_cells = 0usize;
    for c in &clusters {
        if truncated_cells + c.width + 1 > max_cells {
            break;
        }
        out.push_str(&s[c.byte_start..c.byte_start + c.byte_len]);
        truncated_cells += c.width;
    }
    out.push('…');
    out
}

fn clamp_chars_with_indicator(s: &str, max_cells: usize) -> String {
    if max_cells == 0 {
        return String::new();
    }

    if text_width(s) <= max_cells {
        return s.to_string();
    }
    clamp_chars_plain(s, max_cells)
}

#[cfg(test)]
fn clamp_chars_with_hint(s: &str, max_cells: usize) -> String {
    clamp_chars_with_indicator(s, max_cells)
}

fn login_input_is_non_secret_command(state: &TuiState) -> bool {
    state.pending_login_provider.is_none()
        && crate::is_slash_command(&state.login_input)
        && !crate::slash_login_contains_secret(&state.login_input)
}

fn input_is_login_secret(state: &TuiState) -> bool {
    if state.pending_login_provider.is_some() {
        true
    } else if !state.login_input.is_empty() {
        !login_input_is_non_secret_command(state)
    } else {
        crate::slash_login_contains_secret(&state.input)
    }
}

fn input_editor_text(state: &TuiState) -> Cow<'_, str> {
    if input_is_login_secret(state) {
        if state.login_input.is_empty() && state.input.is_empty() {
            Cow::Borrowed("Paste credentials…")
        } else {
            Cow::Borrowed("••••••••")
        }
    } else if !state.login_input.is_empty() {
        Cow::Borrowed(state.login_input.as_str())
    } else if let Some(preview) = &state.input_display_override {
        Cow::Borrowed(preview.as_str())
    } else if state.input.is_empty() {
        Cow::Borrowed(" ❯ Type a request…   @ files · / commands")
    } else {
        Cow::Borrowed(state.input.as_str())
    }
}

fn input_display_cursor(state: &TuiState) -> usize {
    if input_is_login_secret(state) || state.input_display_override.is_some() {
        input_editor_text(state).len()
    } else if !state.login_input.is_empty() {
        state.login_cursor
    } else if state.input.is_empty() {
        " ❯ ".len()
    } else {
        state.cursor
    }
}

fn input_panel_height(state: &TuiState, area_height: u16, area_width: u16) -> u16 {
    let available = area_height.saturating_sub(1).max(1);
    let min_panel = 3.min(available);
    let ratio_cap = ((area_height as f32) * 0.5).round() as u16;
    let max_panel = INPUT_MAX_PANEL_ROWS
        .min(ratio_cap.max(min_panel))
        .min(available);

    let cols = area_width.saturating_sub(2).max(1) as usize;
    let editor_text = input_editor_text(state);
    let (wrapped, _, _) =
        wrap_input_visual(editor_text.as_ref(), input_display_cursor(state), cols);
    let text_rows = wrapped.len().max(1) as u16;
    let desired = text_rows.saturating_add(2);
    desired.clamp(min_panel, max_panel)
}

fn count_words(s: &str) -> usize {
    s.split_whitespace().count()
}

#[cfg(test)]
fn split_display_paragraphs(s: &str) -> Vec<&str> {
    let mut result = Vec::new();
    let mut start = 0;
    let mut in_blank = false;
    let mut blank_start = 0;
    for (i, ch) in s.char_indices() {
        if ch == '\n' {
            let rest = &s[i + 1..];
            if (rest.starts_with('\n') || rest.is_empty()) && !in_blank && start < i {
                result.push(&s[start..i]);
                in_blank = true;
                blank_start = i;
            }
        } else if in_blank {
            result.push(s[blank_start..i].trim_end_matches('\n'));
            start = i;
            in_blank = false;
        }
    }
    if start < s.len() {
        result.push(&s[start..]);
    }
    if result.is_empty() {
        result.push(s);
    }
    result
}

#[cfg(test)]
fn abstract_input_for_display(input: &str) -> Option<String> {
    let paragraphs = split_display_paragraphs(input);
    let mut spans = Vec::new();
    let mut offset = 0usize;

    for para in paragraphs {
        let leading = input[offset..]
            .find(para)
            .map(|relative| offset + relative)
            .unwrap_or(offset);
        let end = leading.saturating_add(para.len());
        let words = count_words(para);
        if words > PASTE_WORD_THRESHOLD {
            spans.push(InputPreviewSpan {
                start: leading,
                end,
                words,
            });
        }
        offset = end;
    }

    abstract_input_with_spans(input, &spans)
}

fn abstract_input_with_spans(input: &str, spans: &[InputPreviewSpan]) -> Option<String> {
    if spans.is_empty() {
        return None;
    }

    let mut sorted = spans
        .iter()
        .filter(|span| {
            span.start < span.end
                && span.end <= input.len()
                && input.is_char_boundary(span.start)
                && input.is_char_boundary(span.end)
        })
        .cloned()
        .collect::<Vec<_>>();
    sorted.sort_by_key(|span| span.start);

    let mut out = String::with_capacity(input.len().min(512));
    let mut cursor = 0usize;
    let mut paste_idx = 0usize;
    for span in sorted {
        if span.start < cursor {
            continue;
        }
        out.push_str(&input[cursor..span.start]);
        paste_idx += 1;
        out.push_str(&format!(
            "[paste #{paste_idx} +{} words hidden]",
            span.words
        ));
        cursor = span.end;
    }
    out.push_str(&input[cursor..]);
    Some(out)
}

#[derive(Clone, Copy, Debug, Default)]
struct DextMarkdownStyleSheet;

impl MarkdownStyleSheet for DextMarkdownStyleSheet {
    fn heading(&self, level: u8) -> Style {
        match level {
            1 => Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
            2 => Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
            3 => Style::default()
                .fg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
            _ => Style::default()
                .fg(Color::Gray)
                .add_modifier(Modifier::BOLD),
        }
    }

    fn code(&self) -> Style {
        Style::default()
    }

    fn link(&self) -> Style {
        Style::default()
            .fg(Color::LightBlue)
            .add_modifier(Modifier::UNDERLINED)
    }

    fn blockquote(&self) -> Style {
        Style::default().fg(Color::Green)
    }

    fn heading_meta(&self) -> Style {
        Style::default().fg(Color::DarkGray)
    }

    fn metadata_block(&self) -> Style {
        Style::default().fg(Color::Gray)
    }
}

fn text_to_static(text: Text<'_>) -> Text<'static> {
    Text {
        alignment: text.alignment,
        style: text.style,
        lines: text
            .lines
            .into_iter()
            .map(|line| Line {
                style: line.style,
                alignment: line.alignment,
                spans: line
                    .spans
                    .into_iter()
                    .map(|span| Span::styled(span.content.into_owned(), span.style))
                    .collect(),
            })
            .collect(),
    }
}

fn rendered_line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>()
}

fn strip_markdown_markers(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    while i < s.len() {
        let rest = &s[i..];
        if rest.starts_with("**") || rest.starts_with("__") {
            i += 2;
            continue;
        }
        if rest.starts_with('`') {
            i += 1;
            continue;
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn clean_markdown_text(mut text: Text<'static>) -> Text<'static> {
    for line in &mut text.lines {
        for span in &mut line.spans {
            let cleaned = strip_markdown_markers(span.content.as_ref());
            span.content = cleaned.into();
        }
        let rendered = rendered_line_text(line);
        let trimmed = rendered.trim_start();
        let mut split_idx = 0usize;
        let mut heading_marks = 0usize;
        for (idx, ch) in trimmed.char_indices() {
            if ch == '#' {
                heading_marks += 1;
                split_idx = idx + ch.len_utf8();
            } else {
                break;
            }
        }
        if (1..=6).contains(&heading_marks) && trimmed[split_idx..].starts_with(' ') {
            let cleaned = trimmed[split_idx..].trim_start().to_string();
            line.spans = vec![Span::styled(
                cleaned,
                line.style
                    .patch(Style::default().add_modifier(Modifier::BOLD)),
            )];
        }
    }
    text
}

fn is_plain_text_code_fence_opener(line: &Line<'_>) -> bool {
    let text = rendered_line_text(line);
    let trimmed = text.trim();
    if trimmed == "```" || trimmed == "~~~" {
        return true;
    }
    let Some(rest) = trimmed
        .strip_prefix("```")
        .or_else(|| trimmed.strip_prefix("~~~"))
    else {
        return false;
    };
    !rest.trim().is_empty()
}

fn is_code_fence_closer(line: &Line<'_>) -> bool {
    let trimmed = rendered_line_text(line).trim().to_string();
    trimmed == "```" || trimmed == "~~~"
}

fn hide_plain_text_code_fence_lines(mut text: Text<'static>) -> Text<'static> {
    let mut lines = Vec::with_capacity(text.lines.len());
    let mut in_plain_text_fence = false;
    for line in text.lines {
        if !in_plain_text_fence && is_plain_text_code_fence_opener(&line) {
            in_plain_text_fence = true;
            continue;
        }
        if in_plain_text_fence && is_code_fence_closer(&line) {
            in_plain_text_fence = false;
            continue;
        }
        lines.push(line);
    }
    text.lines = lines;
    text
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableColumnAlignment {
    Left,
    Center,
    Right,
}

struct ParsedTable {
    rows: Vec<Vec<String>>,
    header_rows: usize,
    alignments: Vec<TableColumnAlignment>,
}

fn parse_md_separator_alignments(line: &str) -> Option<Vec<TableColumnAlignment>> {
    let mut trimmed = line.trim();
    if trimmed.is_empty() || !trimmed.contains('|') {
        return None;
    }
    if let Some(stripped) = trimmed.strip_prefix('|') {
        trimmed = stripped;
    }
    if let Some(stripped) = trimmed.strip_suffix('|') {
        trimmed = stripped;
    }

    let mut alignments = Vec::new();
    for raw in trimmed.split('|') {
        let part = raw.trim();
        if part.is_empty() {
            return None;
        }
        let left = part.starts_with(':');
        let right = part.ends_with(':');
        let core = part.trim_matches(':').trim();
        if core.chars().count() < 3 || !core.chars().all(|c| c == '-') {
            return None;
        }
        let alignment = match (left, right) {
            (true, true) => TableColumnAlignment::Center,
            (false, true) => TableColumnAlignment::Right,
            _ => TableColumnAlignment::Left,
        };
        alignments.push(alignment);
    }

    if alignments.is_empty() {
        None
    } else {
        Some(alignments)
    }
}

fn is_md_separator_row(line: &str) -> bool {
    parse_md_separator_alignments(line).is_some()
}

fn is_ascii_border_row(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.starts_with('+') || !trimmed.ends_with('+') {
        return false;
    }
    if !trimmed.chars().all(|c| matches!(c, '+' | '-' | '=')) {
        return false;
    }
    trimmed.chars().any(|c| c == '-' || c == '=')
}

fn is_ascii_data_row(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.matches('|').count() >= 2
}

fn split_markdown_cells(line: &str) -> Vec<String> {
    let mut trimmed = line.trim();
    if let Some(stripped) = trimmed.strip_prefix('|') {
        trimmed = stripped;
    }
    if let Some(stripped) = trimmed.strip_suffix('|') {
        trimmed = stripped;
    }

    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = trimmed.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if matches!(chars.peek(), Some('|')) {
                current.push('|');
                chars.next();
            } else {
                current.push(ch);
            }
            continue;
        }
        if ch == '|' {
            cells.push(current.trim().to_string());
            current.clear();
            continue;
        }
        current.push(ch);
    }
    cells.push(current.trim().to_string());
    cells
}

fn split_ascii_cells(line: &str) -> Vec<String> {
    let mut trimmed = line.trim();
    if let Some(stripped) = trimmed.strip_prefix('|') {
        trimmed = stripped;
    }
    if let Some(stripped) = trimmed.strip_suffix('|') {
        trimmed = stripped;
    }
    trimmed
        .split('|')
        .map(|cell| cell.trim().to_string())
        .collect()
}

fn normalize_row(mut cells: Vec<String>, col_count: usize) -> Vec<String> {
    cells.truncate(col_count);
    while cells.len() < col_count {
        cells.push(String::new());
    }
    cells
}

fn parse_markdown_table_block(lines: &[&str], start: usize) -> Option<(ParsedTable, usize)> {
    let header_line = *lines.get(start)?;
    let separator_line = *lines.get(start + 1)?;
    if !header_line.contains('|') {
        return None;
    }

    let alignments = parse_md_separator_alignments(separator_line)?;
    let col_count = alignments.len();
    if col_count == 0 {
        return None;
    }

    let mut rows = Vec::new();
    let header = normalize_row(split_markdown_cells(header_line), col_count);
    if header.iter().all(|cell| cell.is_empty()) {
        return None;
    }
    rows.push(header);

    let mut consumed = 2;
    while let Some(line) = lines.get(start + consumed).copied() {
        if line.trim().is_empty() || !line.contains('|') {
            break;
        }
        if parse_md_separator_alignments(line).is_some() {
            break;
        }
        rows.push(normalize_row(split_markdown_cells(line), col_count));
        consumed += 1;
    }

    Some((
        ParsedTable {
            rows,
            header_rows: 1,
            alignments,
        },
        consumed,
    ))
}

fn parse_ascii_table_block(lines: &[&str], start: usize) -> Option<(ParsedTable, usize)> {
    if !is_ascii_border_row(lines.get(start).copied()?) {
        return None;
    }

    let mut rows = Vec::new();
    let mut consumed = 1;
    let mut saw_border_after_rows = false;
    let mut saw_header_separator = false;

    while let Some(line) = lines.get(start + consumed).copied() {
        if line.trim().is_empty() {
            break;
        }
        if is_ascii_border_row(line) {
            if rows.is_empty() {
                return None;
            }
            saw_border_after_rows = true;
            if rows.len() == 1 {
                let next_is_data = lines
                    .get(start + consumed + 1)
                    .copied()
                    .is_some_and(is_ascii_data_row);
                if line.contains('=') || next_is_data {
                    saw_header_separator = true;
                }
            }
            consumed += 1;
            continue;
        }
        if !is_ascii_data_row(line) {
            break;
        }
        rows.push(split_ascii_cells(line));
        consumed += 1;
    }

    if rows.is_empty() || !saw_border_after_rows {
        return None;
    }

    let col_count = rows.iter().map(|row| row.len()).max().unwrap_or(0);
    if col_count == 0 {
        return None;
    }

    let rows = rows
        .into_iter()
        .map(|row| normalize_row(row, col_count))
        .collect();

    Some((
        ParsedTable {
            rows,
            header_rows: usize::from(saw_header_separator),
            alignments: vec![TableColumnAlignment::Left; col_count],
        },
        consumed,
    ))
}

#[cfg(test)]
fn parse_table_lines(lines: &[&str]) -> Option<ParsedTable> {
    parse_markdown_table_block(lines, 0)
        .filter(|(_, consumed)| *consumed == lines.len())
        .map(|(table, _)| table)
        .or_else(|| {
            parse_ascii_table_block(lines, 0)
                .filter(|(_, consumed)| *consumed == lines.len())
                .map(|(table, _)| table)
        })
}

fn normalized_table_cell_text(cell: &str) -> String {
    let no_ansi = strip_ansi_escapes(cell);
    strip_markdown_markers(&no_ansi)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn status_word_value(text: &str) -> Option<bool> {
    match text.trim().to_ascii_lowercase().as_str() {
        "yes" | "y" | "true" | "pass" | "passed" | "ok" | "success" | "succeeded" => Some(true),
        "no" | "n" | "false" | "fail" | "failed" | "error" | "errored" => Some(false),
        _ => None,
    }
}

fn status_icon_value(text: &str) -> Option<(bool, &str)> {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed
        .strip_prefix("✅")
        .or_else(|| trimmed.strip_prefix('✓'))
        .or_else(|| trimmed.strip_prefix('✔'))
    {
        Some((true, rest.trim_start()))
    } else if let Some(rest) = trimmed
        .strip_prefix("❌")
        .or_else(|| trimmed.strip_prefix('✗'))
        .or_else(|| trimmed.strip_prefix('✘'))
        .or_else(|| trimmed.strip_prefix('×'))
    {
        Some((false, rest.trim_start()))
    } else {
        None
    }
}

fn status_token(value: bool) -> String {
    if value { "PASS" } else { "FAIL" }.to_string()
}

fn clean_table_status_cell(cell: &str) -> String {
    let text = normalized_table_cell_text(cell);
    if let Some(value) = status_word_value(&text) {
        return status_token(value);
    }
    if let Some((icon_value, rest)) = status_icon_value(&text) {
        let value = status_word_value(rest).unwrap_or(icon_value);
        if value != icon_value {
            return status_token(false);
        }
        return status_token(value);
    }
    text
}

fn normalize_table_status_cells(table: &mut ParsedTable) {
    if table.header_rows == 0 {
        return;
    }
    let Some(header) = table.rows.first() else {
        return;
    };
    let status_cols = header
        .iter()
        .enumerate()
        .filter_map(|(idx, cell)| {
            let lower = normalized_table_cell_text(cell).to_ascii_lowercase();
            matches!(lower.as_str(), "result" | "status" | "pass" | "ok").then_some(idx)
        })
        .collect::<Vec<_>>();
    for row in table.rows.iter_mut().skip(table.header_rows) {
        for idx in &status_cols {
            if let Some(cell) = row.get_mut(*idx) {
                *cell = clean_table_status_cell(cell);
            }
        }
    }
}

fn table_column_count(table: &ParsedTable) -> usize {
    table
        .rows
        .iter()
        .map(|row| row.len())
        .max()
        .unwrap_or(0)
        .max(table.alignments.len())
}

fn table_header_style(base_style: Style) -> Style {
    base_style.patch(Style::default().add_modifier(Modifier::BOLD))
}

fn buffer_to_lines(buffer: &ratatui::buffer::Buffer, area: Rect) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    for y in 0..area.height {
        let mut spans = Vec::new();
        let mut text_line = String::new();
        let mut current_style: Option<Style> = None;
        let mut hidden_by_wide_symbol = 0usize;
        for x in 0..area.width {
            let cell = &buffer[(x, y)];
            if hidden_by_wide_symbol > 0 {
                hidden_by_wide_symbol -= 1;
                continue;
            }
            let symbol = cell.symbol();
            if symbol.is_empty() {
                continue;
            }
            hidden_by_wide_symbol = unicode_width::UnicodeWidthStr::width(symbol).saturating_sub(1);
            let style = cell.style();
            if current_style == Some(style) {
                text_line.push_str(symbol);
            } else {
                if !text_line.is_empty() {
                    spans.push(Span::styled(
                        std::mem::take(&mut text_line),
                        current_style.unwrap_or_default(),
                    ));
                }
                text_line.push_str(symbol);
                current_style = Some(style);
            }
        }
        if !text_line.is_empty() {
            spans.push(Span::styled(text_line, current_style.unwrap_or_default()));
        }
        if spans.is_empty() {
            out.push(Line::from(""));
        } else {
            out.push(Line::from(spans));
        }
    }
    out
}

const TABLE_CELL_PADDING: usize = 1;
const TABLE_CELL_MIN_WIDTH: usize = 3;
const TABLE_RECORD_FALLBACK_MIN_WIDTH: usize = 8;

fn table_cell_text(cell: &str) -> String {
    normalized_table_cell_text(cell)
}

fn table_grid_total_width(widths: &[usize]) -> usize {
    if widths.is_empty() {
        return 0;
    }
    widths.iter().sum::<usize>() + widths.len() * (TABLE_CELL_PADDING * 2 + 1) + 1
}

fn table_uncapped_widths(table: &ParsedTable) -> Vec<usize> {
    let col_count = table_column_count(table);
    let mut widths = vec![TABLE_CELL_MIN_WIDTH; col_count];
    for row in &table.rows {
        for (ci, cell) in row.iter().enumerate().take(col_count) {
            widths[ci] = widths[ci].max(text_width(&table_cell_text(cell)));
        }
    }
    widths
}

fn table_grid_widths(
    table: &ParsedTable,
    max_total_width: usize,
) -> Option<(Vec<usize>, Vec<usize>)> {
    let col_count = table_column_count(table);
    if col_count == 0 {
        return None;
    }
    let min_total = table_grid_total_width(&vec![TABLE_CELL_MIN_WIDTH; col_count]);
    if max_total_width < min_total {
        return None;
    }

    let uncapped = table_uncapped_widths(table);
    let content_budget =
        max_total_width.saturating_sub(col_count * (TABLE_CELL_PADDING * 2 + 1) + 1);
    let mut widths = uncapped
        .iter()
        .map(|width| (*width).max(TABLE_CELL_MIN_WIDTH))
        .collect::<Vec<_>>();

    let mut low = TABLE_CELL_MIN_WIDTH;
    let mut high = content_budget.max(low);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if widths.iter().map(|width| (*width).min(mid)).sum::<usize>() <= content_budget {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    for width in &mut widths {
        *width = (*width).min(low);
    }
    let mut remaining = content_budget.saturating_sub(widths.iter().sum());
    for (width, natural) in widths.iter_mut().zip(&uncapped) {
        if remaining > 0 && *width < *natural {
            *width += 1;
            remaining -= 1;
        }
    }

    (widths.iter().sum::<usize>() <= content_budget).then_some((widths, uncapped))
}

fn table_should_render_records(
    table: &ParsedTable,
    widths: &[usize],
    uncapped: &[usize],
    max_total_width: usize,
) -> bool {
    let col_count = widths.len();
    let body_rows = table
        .rows
        .len()
        .saturating_sub(table.header_rows.min(table.rows.len()));
    if body_rows == 0 {
        return false;
    }
    if col_count >= 5 && max_total_width < 96 {
        return true;
    }
    if col_count >= 3 && max_total_width < 40 {
        return true;
    }
    widths
        .iter()
        .zip(uncapped.iter())
        .any(|(width, natural)| *width <= 6 && *natural > width.saturating_mul(3))
}

fn table_border_line(
    widths: &[usize],
    left: char,
    join: char,
    right: char,
    border_style: Style,
) -> Line<'static> {
    let mut text = String::new();
    text.push(left);
    for (idx, width) in widths.iter().enumerate() {
        text.push_str(&"─".repeat(width.saturating_add(TABLE_CELL_PADDING * 2)));
        text.push(if idx + 1 == widths.len() { right } else { join });
    }
    Line::from(Span::styled(text, border_style))
}

fn table_wrap_cell(cell: &str, width: usize) -> Vec<String> {
    let text = table_cell_text(cell);
    if text.is_empty() {
        vec![String::new()]
    } else {
        wrap_plain_words_visual(&text, width.max(1))
    }
}

fn table_alignment_padding(
    alignment: TableColumnAlignment,
    content_width: usize,
    target_width: usize,
) -> (usize, usize) {
    let remaining = target_width.saturating_sub(content_width);
    match alignment {
        TableColumnAlignment::Left => (0, remaining),
        TableColumnAlignment::Center => (remaining / 2, remaining.saturating_sub(remaining / 2)),
        TableColumnAlignment::Right => (remaining, 0),
    }
}

fn render_table_grid_row(
    row: &[String],
    widths: &[usize],
    alignments: &[TableColumnAlignment],
    row_style: Style,
    border_style: Style,
) -> Vec<Line<'static>> {
    let wrapped = widths
        .iter()
        .enumerate()
        .map(|(ci, width)| table_wrap_cell(row.get(ci).map(String::as_str).unwrap_or(""), *width))
        .collect::<Vec<_>>();
    let row_height = wrapped.iter().map(Vec::len).max().unwrap_or(1).max(1);
    let mut lines = Vec::with_capacity(row_height);

    for line_idx in 0..row_height {
        let mut spans = vec![Span::styled("│".to_string(), border_style)];
        for (ci, width) in widths.iter().enumerate() {
            let content = wrapped[ci].get(line_idx).map(String::as_str).unwrap_or("");
            let alignment = alignments
                .get(ci)
                .copied()
                .unwrap_or(TableColumnAlignment::Left);
            let (left_pad, right_pad) =
                table_alignment_padding(alignment, text_width(content), *width);
            spans.push(Span::raw(" ".repeat(TABLE_CELL_PADDING + left_pad)));
            if !content.is_empty() {
                spans.push(Span::styled(content.to_string(), row_style));
            }
            spans.push(Span::raw(" ".repeat(right_pad + TABLE_CELL_PADDING)));
            spans.push(Span::styled("│".to_string(), border_style));
        }
        lines.push(Line::from(spans));
    }

    lines
}

fn table_record_rule(width: usize, left: char, right: char, border_style: Style) -> Line<'static> {
    let inner = width.saturating_sub(2);
    Line::from(Span::styled(
        format!("{left}{}{right}", "─".repeat(inner)),
        border_style,
    ))
}

fn table_record_line(
    content: &str,
    content_style: Style,
    width: usize,
    border_style: Style,
) -> Line<'static> {
    let inner = width.saturating_sub(4).max(1);
    let content_width = text_width(content).min(inner);
    let right_pad = inner.saturating_sub(content_width);
    Line::from(vec![
        Span::styled("│ ".to_string(), border_style),
        Span::styled(content.to_string(), content_style),
        Span::raw(" ".repeat(right_pad)),
        Span::styled(" │".to_string(), border_style),
    ])
}

fn render_table_records(
    table: &ParsedTable,
    base_style: Style,
    max_total_width: usize,
) -> Vec<Line<'static>> {
    let col_count = table_column_count(table);
    if col_count == 0 {
        return Vec::new();
    }
    if max_total_width < TABLE_RECORD_FALLBACK_MIN_WIDTH {
        return table
            .rows
            .iter()
            .flat_map(|row| {
                row.iter()
                    .map(|cell| Line::from(Span::styled(table_cell_text(cell), base_style)))
                    .collect::<Vec<_>>()
            })
            .collect();
    }

    let header_rows = table.header_rows.min(table.rows.len());
    let labels = if header_rows > 0 {
        (0..col_count)
            .map(|ci| {
                let label =
                    table_cell_text(table.rows[0].get(ci).map(String::as_str).unwrap_or(""));
                if label.is_empty() {
                    format!("Column {}", ci + 1)
                } else {
                    label
                }
            })
            .collect::<Vec<_>>()
    } else {
        (0..col_count)
            .map(|ci| format!("Column {}", ci + 1))
            .collect::<Vec<_>>()
    };

    let width = max_total_width;
    let inner = width.saturating_sub(4).max(1);
    let border_style = Style::default().fg(Color::DarkGray);
    let label_style = base_style.patch(Style::default().fg(Color::Gray));
    let mut lines = vec![table_record_rule(width, '┌', '┐', border_style)];
    let mut wrote_record = false;

    for row in table.rows.iter().skip(header_rows) {
        if wrote_record {
            lines.push(table_record_rule(width, '├', '┤', border_style));
        }
        wrote_record = true;
        let mut wrote_field = false;
        for ci in 0..col_count {
            let value = table_cell_text(row.get(ci).map(String::as_str).unwrap_or(""));
            if value.is_empty() {
                continue;
            }
            let label = labels.get(ci).map(String::as_str).unwrap_or("item");
            let text = format!("{label}: {value}");
            for (line_idx, wrapped) in wrap_plain_words_visual(&text, inner)
                .into_iter()
                .enumerate()
            {
                let style = if line_idx == 0 {
                    label_style
                } else {
                    base_style
                };
                lines.push(table_record_line(&wrapped, style, width, border_style));
            }
            wrote_field = true;
        }
        if !wrote_field {
            lines.push(table_record_line("—", base_style, width, border_style));
        }
    }

    if !wrote_record {
        let header = table
            .rows
            .first()
            .map(|row| {
                row.iter()
                    .map(|cell| table_cell_text(cell))
                    .collect::<Vec<_>>()
                    .join(" · ")
            })
            .unwrap_or_default();
        lines.push(table_record_line(
            &header,
            table_header_style(base_style),
            width,
            border_style,
        ));
    }
    lines.push(table_record_rule(width, '└', '┘', border_style));
    lines
}

fn render_table_lines(
    table: &ParsedTable,
    base_style: Style,
    max_total_width: usize,
) -> Vec<Line<'static>> {
    let Some((widths, uncapped)) = table_grid_widths(table, max_total_width) else {
        return render_table_records(table, base_style, max_total_width.max(1));
    };
    if table_should_render_records(table, &widths, &uncapped, max_total_width) {
        return render_table_records(table, base_style, max_total_width.max(1));
    }

    let border_style = Style::default().fg(Color::DarkGray);
    let header_rows = table.header_rows.min(table.rows.len());
    let mut lines = vec![table_border_line(&widths, '┌', '┬', '┐', border_style)];

    for (row_idx, row) in table.rows.iter().enumerate() {
        let row_style = if row_idx < header_rows {
            table_header_style(base_style)
        } else {
            base_style
        };
        lines.extend(render_table_grid_row(
            row,
            &widths,
            &table.alignments,
            row_style,
            border_style,
        ));
        if row_idx + 1 < table.rows.len() {
            lines.push(table_border_line(&widths, '├', '┼', '┤', border_style));
        }
    }

    lines.push(table_border_line(&widths, '└', '┴', '┘', border_style));
    lines
}

fn text_width(s: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(strip_markdown_markers(&strip_ansi_escapes(s)).as_str())
}

fn transcript_content_rect(area: Rect) -> Rect {
    area
}

fn transcript_render_width(width: u16) -> u16 {
    width.saturating_sub(TRANSCRIPT_WRAP_GUARD_COLS).max(1)
}

fn is_table_separator_line(line: &str) -> bool {
    is_md_separator_row(line) || is_ascii_border_row(line)
}

fn has_table_marker(text: &str) -> bool {
    text.lines()
        .any(|line| line.contains('|') || is_ascii_border_row(line))
}

fn fence_delimiter(line: &str) -> Option<char> {
    let trimmed = line.trim_start_matches(' ');
    if line.len() - trimmed.len() > 3 {
        return None;
    }
    if trimmed.starts_with("```") {
        Some('`')
    } else if trimmed.starts_with("~~~") {
        Some('~')
    } else {
        None
    }
}

fn fence_info(line: &str) -> Option<(char, &str)> {
    let trimmed = line.trim_start();
    let delimiter = fence_delimiter(line)?;
    Some((delimiter, trimmed.trim_start_matches(delimiter).trim()))
}

fn markdown_table_fence_delimiter(line: &str) -> Option<char> {
    let (delimiter, info) = fence_info(line)?;
    let lower = info.to_ascii_lowercase();
    let lang = lower
        .trim_start_matches('{')
        .trim_start_matches('.')
        .split(|ch: char| ch.is_whitespace() || ch == '}' || ch == ',')
        .next()
        .unwrap_or_default();
    matches!(lang, "md" | "markdown").then_some(delimiter)
}

fn find_fence_close(lines: &[&str], start: usize, delimiter: char) -> Option<usize> {
    let count = lines[start]
        .trim_start()
        .chars()
        .take_while(|ch| *ch == delimiter)
        .count();
    lines
        .iter()
        .enumerate()
        .skip(start + 1)
        .find_map(|(idx, line)| {
            let trimmed = line.trim();
            let closing = trimmed.chars().take_while(|ch| *ch == delimiter).count();
            (fence_delimiter(line) == Some(delimiter)
                && closing >= count
                && trimmed[closing..].trim().is_empty())
            .then_some(idx)
        })
}

fn has_parseable_table(lines: &[&str], start: usize, end: usize) -> bool {
    let body = &lines[start..end];
    let mut i = 0usize;
    while i < body.len() {
        if parse_markdown_table_block(body, i)
            .or_else(|| parse_ascii_table_block(body, i))
            .is_some()
        {
            return true;
        }
        i += 1;
    }
    false
}

fn push_table_blocks<'a>(
    blocks: &mut Vec<EitherBlock<'a>>,
    raw_lines: &'a [&'a str],
    start: usize,
    end: usize,
    protected: &HashMap<usize, usize>,
) {
    let mut markdown_start = start;
    let mut i = start;
    while i < end {
        if let Some(&block_end) = protected.get(&i) {
            i = block_end.min(end);
            continue;
        }
        if let Some(delimiter) = fence_delimiter(raw_lines[i]) {
            i = find_fence_close(raw_lines, i, delimiter).map_or(end, |close| close + 1);
            continue;
        }
        let parsed = parse_markdown_table_block(raw_lines, i)
            .or_else(|| parse_ascii_table_block(raw_lines, i));
        if let Some((mut table, consumed)) = parsed
            && i + consumed <= end
        {
            normalize_table_status_cells(&mut table);
            if markdown_start < i {
                blocks.push(EitherBlock::Markdown(&raw_lines[markdown_start..i]));
            }
            blocks.push(EitherBlock::Table(table));
            i += consumed;
            markdown_start = i;
            continue;
        }
        i += 1;
    }
    if markdown_start < end {
        blocks.push(EitherBlock::Markdown(&raw_lines[markdown_start..end]));
    }
}

fn markdown_text(body: &str, base_style: Style, max_total_width: u16) -> Text<'static> {
    let sanitized = sanitize_display_text(body);
    let options = MarkdownOptions::new(DextMarkdownStyleSheet);
    if !has_table_marker(&sanitized)
        && !sanitized
            .lines()
            .any(|line| fence_delimiter(line).is_some())
    {
        return clean_markdown_text(hide_plain_text_code_fence_lines(
            text_to_static(from_str_with_options(&sanitized, &options)).style(base_style),
        ));
    }

    let parser = pulldown_cmark::Parser::new(&sanitized);
    let mut definitions = parser
        .reference_definitions()
        .iter()
        .map(|(_, definition)| definition.span.clone())
        .collect::<Vec<_>>();
    definitions.sort_by_key(|range| range.start);
    let definitions = definitions
        .into_iter()
        .map(|range| &sanitized[range])
        .collect::<Vec<_>>()
        .join("\n");
    let line_offsets = std::iter::once(0)
        .chain(sanitized.match_indices('\n').map(|(offset, _)| offset + 1))
        .collect::<Vec<_>>();
    let mut protected = HashMap::new();
    let mut fences = HashMap::new();
    let mut depth = 0usize;
    for (event, range) in parser.into_offset_iter() {
        match event {
            pulldown_cmark::Event::Start(tag) => {
                if depth == 0 {
                    let start = line_offsets
                        .partition_point(|&offset| offset <= range.start)
                        .saturating_sub(1);
                    let end = line_offsets.partition_point(|&offset| offset < range.end);
                    if matches!(
                        tag,
                        pulldown_cmark::Tag::CodeBlock(_)
                            | pulldown_cmark::Tag::List(_)
                            | pulldown_cmark::Tag::BlockQuote(_)
                            | pulldown_cmark::Tag::HtmlBlock
                    ) {
                        protected.insert(start, end);
                    }
                    if matches!(
                        tag,
                        pulldown_cmark::Tag::CodeBlock(pulldown_cmark::CodeBlockKind::Fenced(_))
                    ) {
                        fences.insert(start, end);
                    }
                }
                depth += 1;
            }
            pulldown_cmark::Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    let raw_lines: Vec<&str> = sanitized.lines().collect();
    let mut blocks: Vec<EitherBlock> = Vec::new();
    let mut markdown_start = 0usize;
    let mut i = 0usize;

    while i < raw_lines.len() {
        if let Some(&end) = fences.get(&i)
            && let Some(delim) = fence_delimiter(raw_lines[i])
        {
            if let Some(close) = find_fence_close(&raw_lines[..end.min(raw_lines.len())], i, delim)
            {
                if fence_info(raw_lines[i]).is_some_and(|(_, info)| {
                    info.split_whitespace()
                        .next()
                        .is_some_and(|lang| lang.eq_ignore_ascii_case("mermaid"))
                }) {
                    push_table_blocks(&mut blocks, &raw_lines, markdown_start, i, &protected);
                    blocks.push(EitherBlock::Diagram(&raw_lines[i + 1..close]));
                } else if markdown_table_fence_delimiter(raw_lines[i]).is_some()
                    && has_parseable_table(&raw_lines, i + 1, close)
                {
                    push_table_blocks(&mut blocks, &raw_lines, markdown_start, i, &protected);
                    push_table_blocks(&mut blocks, &raw_lines, i + 1, close, &protected);
                } else {
                    i = close + 1;
                    continue;
                }
                i = close + 1;
                markdown_start = i;
                continue;
            }
            push_table_blocks(&mut blocks, &raw_lines, markdown_start, i, &protected);
            blocks.push(EitherBlock::Markdown(&raw_lines[i..]));
            markdown_start = raw_lines.len();
            break;
        }

        i = protected.get(&i).copied().unwrap_or(i + 1);
    }

    push_table_blocks(
        &mut blocks,
        &raw_lines,
        markdown_start,
        raw_lines.len(),
        &protected,
    );

    let mut result_lines: Vec<Line<'static>> = Vec::new();
    let mut pending_gap = false;
    for block in blocks {
        if let EitherBlock::Markdown(lines) = &block {
            if lines.iter().all(|line| line.trim().is_empty()) {
                pending_gap |= !lines.is_empty();
                continue;
            }
            pending_gap |= lines.first().is_some_and(|line| line.trim().is_empty());
        }
        if pending_gap
            && result_lines
                .last()
                .is_some_and(|line| !rendered_line_text(line).trim().is_empty())
        {
            result_lines.push(Line::default());
        }
        pending_gap = false;
        match block {
            EitherBlock::Markdown(lines) => {
                pending_gap = lines.last().is_some_and(|line| line.trim().is_empty());
                let joined = if definitions.is_empty() {
                    lines.join("\n")
                } else {
                    format!("{definitions}\n\n{}", lines.join("\n"))
                };
                let rendered = text_to_static(from_str_with_options(&joined, &options));
                result_lines.extend(
                    clean_markdown_text(hide_plain_text_code_fence_lines(
                        rendered.style(base_style),
                    ))
                    .lines,
                );
            }
            EitherBlock::Diagram(source) => {
                let source = source.join("\n");
                match crate::diagram::render(&source, max_total_width as usize) {
                    Ok(diagram) => result_lines.extend(diagram.into_iter().map(|row| {
                        Line::from(
                            row.into_iter()
                                .map(|span| {
                                    let style = match span.role {
                                        crate::diagram::Role::Node => base_style.fg(Color::Cyan),
                                        crate::diagram::Role::Edge => base_style.fg(Color::Blue),
                                        crate::diagram::Role::Label => base_style,
                                    };
                                    Span::styled(span.text, style)
                                })
                                .collect::<Vec<_>>(),
                        )
                    })),
                    Err(error) => {
                        result_lines.push(Line::from(Span::styled(
                            error.notice(),
                            base_style.fg(Color::DarkGray),
                        )));
                        result_lines.extend(
                            source
                                .lines()
                                .map(|line| Line::from(Span::styled(line.to_string(), base_style))),
                        );
                    }
                }
            }
            EitherBlock::Table(table) => {
                result_lines.extend(render_table_lines(
                    &table,
                    base_style,
                    max_total_width as usize,
                ));
            }
        }
    }

    Text::from(result_lines)
}

enum EitherBlock<'a> {
    Markdown(&'a [&'a str]),
    Diagram(&'a [&'a str]),
    Table(ParsedTable),
}

fn push_prefixed_text(
    lines: &mut Vec<Line<'static>>,
    text: Text<'static>,
    prefix: &str,
    prefix_style: Style,
    target_width: u16,
) {
    let prefix_w = text_width(prefix);
    let available_content_width = (target_width as usize).saturating_sub(prefix_w);
    if text.lines.is_empty() {
        lines.push(Line::from(vec![Span::styled(
            prefix.to_string(),
            prefix_style,
        )]));
        return;
    }
    for line in text.lines {
        let mut spans = Vec::with_capacity(line.spans.len().saturating_add(1));
        spans.push(Span::styled(prefix.to_string(), prefix_style));
        let mut remaining = available_content_width;
        for span in line.spans {
            if remaining == 0 {
                break;
            }
            let content = span.content.into_owned();
            let width = unicode_width::UnicodeWidthStr::width(content.as_str());
            if width <= remaining {
                remaining = remaining.saturating_sub(width);
                spans.push(Span::styled(content, span.style));
            } else {
                let clipped = clamp_chars_with_indicator(&content, remaining);
                if !clipped.is_empty() {
                    spans.push(Span::styled(clipped, span.style));
                }
                break;
            }
        }
        lines.push(Line {
            style: line.style,
            alignment: line.alignment,
            spans,
        });
    }
}

fn push_prefixed_wrapped_line(
    lines: &mut Vec<Line<'static>>,
    prefix: &str,
    prefix_style: Style,
    body: &str,
    body_style: Style,
    target_width: u16,
) {
    let content_width = (target_width as usize)
        .saturating_sub(text_width(prefix))
        .max(1);
    let wrapped = wrap_plain_visual(body, content_width)
        .into_iter()
        .map(|row| Line::from(Span::styled(row, body_style)))
        .collect::<Vec<_>>();
    push_prefixed_text(
        lines,
        Text::from(wrapped),
        prefix,
        prefix_style,
        target_width,
    );
}

fn split_display_cells(s: &str, max_cells: usize) -> (String, String) {
    let sanitized = strip_ansi_escapes(s);
    let s = sanitized.as_str();
    if max_cells == 0 || s.is_empty() {
        return (String::new(), s.to_string());
    }

    let mut cells = 0usize;
    let mut end = 0usize;
    for c in display_clusters(s) {
        if cells + c.width > max_cells {
            if end == 0 {
                let next = c.byte_start + c.byte_len;
                return ("…".to_string(), s[next..].to_string());
            }
            break;
        }
        cells += c.width;
        end = c.byte_start + c.byte_len;
    }

    if end >= s.len() {
        (s.to_string(), String::new())
    } else {
        (s[..end].to_string(), s[end..].to_string())
    }
}

fn spans_display_width(spans: &[Span<'static>]) -> usize {
    spans
        .iter()
        .map(|span| text_width(span.content.as_ref()))
        .sum()
}

fn clip_spans_to_width(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Span<'static>> {
    let mut out = Vec::new();
    let mut remaining = max_width;
    for span in spans {
        if remaining == 0 {
            break;
        }
        let style = span.style;
        let content = strip_markdown_markers(span.content.as_ref());
        let width = text_width(&content);
        if width <= remaining {
            remaining = remaining.saturating_sub(width);
            out.push(Span::styled(content, style));
        } else {
            let (chunk, _) = split_display_cells(&content, remaining);
            if !chunk.is_empty() {
                out.push(Span::styled(chunk, style));
            }
            break;
        }
    }
    out
}

fn push_wrapped_spans_with_prefix(
    lines: &mut Vec<Line<'static>>,
    first_prefix: Vec<Span<'static>>,
    continuation_prefix: Vec<Span<'static>>,
    body_spans: Vec<Span<'static>>,
    width: u16,
) {
    let max_width = width.max(1) as usize;
    let continuation_prefix = if spans_display_width(&continuation_prefix) < max_width {
        continuation_prefix
    } else {
        Vec::new()
    };
    let mut pending = body_spans
        .into_iter()
        .filter(|span| !span.content.is_empty())
        .collect::<VecDeque<_>>();

    if pending.is_empty() {
        lines.push(Line::from(clip_spans_to_width(first_prefix, max_width)));
        return;
    }

    let mut first = true;
    while first || !pending.is_empty() {
        let prefix = if first {
            first_prefix.clone()
        } else {
            continuation_prefix.clone()
        };
        let mut line_spans = if spans_display_width(&prefix) > max_width {
            clip_spans_to_width(prefix, max_width)
        } else {
            prefix
        };
        let mut available = max_width.saturating_sub(spans_display_width(&line_spans));

        while available > 0 {
            let Some(span) = pending.pop_front() else {
                break;
            };
            let style = span.style;
            let content = strip_markdown_markers(span.content.as_ref());
            let width = text_width(&content);
            if width <= available {
                available = available.saturating_sub(width);
                line_spans.push(Span::styled(content, style));
            } else {
                let (chunk, rest) = split_display_cells(&content, available);
                if !chunk.is_empty() {
                    line_spans.push(Span::styled(chunk, style));
                }
                if !rest.is_empty() {
                    pending.push_front(Span::styled(rest, style));
                }
                break;
            }
        }

        lines.push(Line::from(line_spans));
        first = false;
    }
}

fn answer_live_markdown_text(body: &str, width: u16) -> Text<'static> {
    use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag};
    let mut depth = 0usize;
    for (event, range) in Parser::new(body).into_offset_iter() {
        let top_level = depth == 0;
        match &event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        if top_level
            && let Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) = event
            && info
                .split_whitespace()
                .next()
                .is_some_and(|lang| lang.eq_ignore_ascii_case("mermaid"))
        {
            let block = &body[range.clone()];
            let lines = block.lines().collect::<Vec<_>>();
            let closed = lines
                .first()
                .and_then(|line| fence_delimiter(line))
                .is_some_and(|delimiter| find_fence_close(&lines, 0, delimiter).is_some())
                && (block.ends_with('\n') || body[range.end..].starts_with('\n'));
            if !closed {
                let mut text = answer_markdown_text(&body[..range.start], width);
                text.lines.push(Line::from(Span::styled(
                    "Diagram · drawing…",
                    Style::default().fg(Color::DarkGray),
                )));
                return text;
            }
        }
    }
    answer_markdown_text(body, width)
}

fn answer_markdown_text(body: &str, width: u16) -> Text<'static> {
    let mut text = markdown_text(body, Style::default(), width);
    // Block slices retain the blank separator after the preceding block. An
    // isolated Markdown parse would otherwise discard it as leading whitespace.
    if body.starts_with('\n') && !body.trim().is_empty() {
        text.lines.insert(0, Line::default());
    }
    text
}

fn push_answer_part(
    lines: &mut Vec<Line<'static>>,
    body: &str,
    first: bool,
    last: bool,
    dim_prefix: bool,
    width: u16,
) {
    if first {
        lines.push(Line::from(vec![
            Span::styled("┌─ ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                "dext",
                Style::default()
                    .fg(if dim_prefix {
                        Color::DarkGray
                    } else {
                        Color::Blue
                    })
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }
    if !body.is_empty() {
        let content_width = width.saturating_sub(2).max(1);
        let text = answer_markdown_text(body, content_width);
        let height = count_lines_by_width(&text, content_width);
        let area = Rect::new(0, 0, content_width, height.min(ANSWER_ROW_LIMIT) as u16);
        let mut buffer = ratatui::buffer::Buffer::empty(area);
        Widget::render(
            Paragraph::new(text.clone()).wrap(Wrap { trim: false }),
            area,
            &mut buffer,
        );
        let mut wrapped = buffer_to_lines(&buffer, area);
        if height > ANSWER_ROW_LIMIT {
            let marker = collect_wrapped_lines(
                &Text::raw("[answer row display limit reached]"),
                content_width,
            );
            let suffix = Text::from(text.lines[text.lines.len().saturating_sub(4)..].to_vec());
            let mut tail = collect_wrapped_tail(&suffix, content_width, 0, 8);
            if tail
                .first()
                .is_some_and(|line| rendered_line_text(line) == "…")
            {
                tail.remove(0);
            }
            wrapped.truncate(ANSWER_ROW_LIMIT.saturating_sub(marker.len() + tail.len()));
            wrapped.extend(marker);
            wrapped.extend(tail);
        }
        push_prefixed_text(
            lines,
            Text::from(wrapped),
            "│ ",
            Style::default().fg(Color::DarkGray),
            width,
        );
    }
    if last {
        lines.push(Line::from(Span::styled(
            "└",
            Style::default().fg(Color::DarkGray),
        )));
    }
}

fn push_swim_markdown_card(
    lines: &mut Vec<Line<'static>>,
    lane: &str,
    lane_color: Color,
    body: &str,
    body_style: Style,
    width: u16,
) {
    lines.push(Line::from(vec![
        Span::styled("┌─ ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            lane.to_string(),
            Style::default().fg(lane_color).add_modifier(Modifier::BOLD),
        ),
    ]));
    let content_width = width.saturating_sub(2).max(1);
    let wrapped = collect_wrapped_lines(
        &markdown_text(body, body_style, content_width),
        content_width,
    );
    push_prefixed_text(
        lines,
        Text::from(wrapped),
        "│ ",
        Style::default().fg(Color::DarkGray),
        width,
    );
    lines.push(Line::from(Span::styled(
        "└",
        Style::default().fg(Color::DarkGray),
    )));
}

fn push_density_separator(
    lines: &mut Vec<Line<'static>>,
    density_rank: usize,
    group_count: usize,
    width: u16,
) {
    if density_rank == 0 {
        return;
    }
    let last_rank = density_rank.saturating_add(group_count.saturating_sub(1));
    let Some(boundary_rank) =
        (density_rank..=last_rank).find(|rank| rank % TOOL_DENSITY_SEPARATOR_EVERY == 0)
    else {
        return;
    };
    let label = format!(" tool call {boundary_rank} ");
    let label_width = text_width(&label);
    let rule_width = (width as usize).saturating_sub(label_width).max(4);
    let left = rule_width / 2;
    let right = rule_width.saturating_sub(left);
    lines.push(Line::from(vec![
        Span::styled("─".repeat(left), Style::default().fg(Color::Indexed(236))),
        Span::styled(label, Style::default().fg(Color::Indexed(242))),
        Span::styled("─".repeat(right), Style::default().fg(Color::Indexed(236))),
    ]));
}

fn render_thinking_unit(text: &str, section_start: bool, width: u16) -> Vec<Line<'static>> {
    let sanitized = sanitize_display_text(text);
    let theme = tui_theme();
    let thinking_style = Style::default()
        .fg(theme.thinking_fg)
        .bg(theme.thinking_bg)
        .add_modifier(Modifier::ITALIC);
    let marker_style = Style::default()
        .fg(theme.thinking_marker)
        .bg(theme.thinking_bg);
    let max_width = width.max(1) as usize;
    let prefix_width = (max_width > text_width("• ")).then_some(text_width("• "));
    let body_width = max_width.saturating_sub(prefix_width.unwrap_or(0)).max(1);
    let cleaned = strip_markdown_markers(&sanitized);
    wrap_plain_words_visual(&cleaned, body_width)
        .into_iter()
        .enumerate()
        .map(|(index, row)| {
            let prefix = prefix_width.map(|_| {
                if section_start && index == 0 {
                    "• "
                } else {
                    "  "
                }
            });
            let mut spans = Vec::with_capacity(2);
            if let Some(prefix) = prefix {
                spans.push(Span::styled(prefix.to_string(), marker_style));
            }
            spans.push(Span::styled(row, thinking_style));
            Line::from(spans).style(Style::default().bg(theme.thinking_bg))
        })
        .collect()
}

fn welcome_approval_value(profile: ApprovalProfile, auto_approved_count: usize) -> String {
    let suffix = if auto_approved_count == 1 {
        "privileged tool runs without confirmation"
    } else {
        "privileged tools run without confirmation"
    };
    match profile {
        ApprovalProfile::Always => {
            format!("Trust mode · {auto_approved_count} {suffix}")
        }
        ApprovalProfile::Ask => "Ask · privileged tools require confirmation".to_string(),
        ApprovalProfile::AutoRead => {
            format!("Auto-read · {auto_approved_count} {suffix}")
        }
        ApprovalProfile::AutoWrite => {
            format!("Auto-write · {auto_approved_count} {suffix}")
        }
        ApprovalProfile::Never => "Never · privileged tools are denied".to_string(),
    }
}

fn welcome_single_line(text: &str) -> String {
    single_line_display_text(text)
}

fn welcome_git(summary: Option<&str>) -> Option<WelcomeGit> {
    let summary = welcome_single_line(summary?.trim());
    if summary.is_empty() {
        return None;
    }
    let (branch, dirty) = summary
        .strip_suffix(" (dirty)")
        .map_or((summary.as_str(), false), |branch| (branch, true));
    Some(WelcomeGit {
        branch: branch.to_string(),
        dirty,
    })
}

fn welcome_session_index(root: &std::path::Path, session_id: &str, session_enabled: bool) -> usize {
    let tracked = session_enabled.then(|| {
        std::fs::read_dir(crate::session::latest_sessions_dir(root))
            .ok()
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                    .count()
                    .saturating_sub(1)
            })
    });
    tracked.flatten().unwrap_or_else(|| {
        let mut hasher = DefaultHasher::new();
        session_id.hash(&mut hasher);
        hasher.finish() as usize
    })
}

fn welcome_effort_label(effort: ThinkingEffort) -> &'static str {
    match effort {
        ThinkingEffort::Off => "Off",
        ThinkingEffort::Minimal => "Minimal",
        ThinkingEffort::Low => "Low",
        ThinkingEffort::Medium => "Medium",
        ThinkingEffort::High => "High",
        ThinkingEffort::XHigh => "XHigh",
        ThinkingEffort::Max => "Max",
    }
}

fn welcome_banner(
    sandbox: &str,
    model: &str,
    thinking_effort: ThinkingEffort,
    approval_profile: ApprovalProfile,
    auto_approved_count: usize,
    git_summary: Option<&str>,
    session_index: usize,
) -> WelcomeBanner {
    WelcomeBanner {
        cwd: welcome_single_line(&home_tilde(sandbox)),
        model: format!(
            "{} · {} reasoning",
            welcome_single_line(&status_model_label(model)),
            welcome_effort_label(thinking_effort)
        ),
        approval: welcome_approval_value(approval_profile, auto_approved_count),
        git: welcome_git(git_summary),
        tip_index: session_index % TIPS.len(),
    }
}

fn welcome_width(text: &str) -> usize {
    unicode_width::UnicodeWidthStr::width(text)
}

fn truncate_cells_ascii(text: &str, max_cells: usize) -> String {
    if welcome_width(text) <= max_cells {
        return text.to_string();
    }
    if max_cells <= 3 {
        return ".".repeat(max_cells);
    }
    let keep = max_cells - 3;
    let mut out = String::new();
    let mut cells = 0usize;
    for cluster in display_clusters(text) {
        if cells + cluster.width > keep {
            break;
        }
        out.push_str(&text[cluster.byte_start..cluster.byte_start + cluster.byte_len]);
        cells += cluster.width;
    }
    out.push_str("...");
    out
}

fn truncate_path_for_cells(path: &str, max_cells: usize) -> String {
    if welcome_width(path) <= max_cells {
        return path.to_string();
    }
    if max_cells <= 3 {
        return ".".repeat(max_cells);
    }
    let budget = max_cells - 3;
    let clusters = display_clusters(path);
    let mut start = path.len();
    let mut cells = 0usize;
    for cluster in clusters.iter().rev() {
        if cells + cluster.width > budget {
            break;
        }
        start = cluster.byte_start;
        cells += cluster.width;
    }
    format!("...{}", &path[start..])
}

fn welcome_right_alignment_padding(
    left: &str,
    right: &str,
    width: usize,
    minimum_gap: usize,
) -> Option<usize> {
    let occupied = welcome_width(left)
        .saturating_add(welcome_width(right))
        .saturating_add(minimum_gap);
    (occupied <= width).then(|| width - welcome_width(left) - welcome_width(right))
}

fn welcome_right_segment(cwd: &str, git: Option<&WelcomeGit>, available_cells: usize) -> String {
    if available_cells == 0 {
        return String::new();
    }
    let suffix = git.map_or_else(String::new, |git| {
        let marker = if git.dirty { '✗' } else { '✓' };
        format!(" · {} {marker}", truncate_cells_ascii(&git.branch, 24))
    });
    if welcome_width(&suffix) >= available_cells {
        return truncate_cells_ascii(&suffix, available_cells);
    }
    let path_cells = available_cells - welcome_width(&suffix);
    format!("{}{}", truncate_path_for_cells(cwd, path_cells), suffix)
}

fn welcome_fact_line(label: &str, value: &str, width: usize, value_style: Style) -> Line<'static> {
    let label_width = WELCOME_LABEL_GUTTER.saturating_sub(2);
    let label_text = truncate_cells_ascii(&format!("  {label:<label_width$}"), width);
    let value_cells = width.saturating_sub(welcome_width(&label_text));
    Line::from(vec![
        Span::styled(label_text, Style::default().fg(Color::DarkGray)),
        Span::styled(truncate_cells_ascii(value, value_cells), value_style),
    ])
}

fn push_welcome_banner_lines(lines: &mut Vec<Line<'static>>, banner: &WelcomeBanner, width: u16) {
    let width = usize::from(width.max(1));
    let content_width = width.saturating_sub(1);
    let brand = "◆ Dext";
    let version = format!("  v{}", env!("CARGO_PKG_VERSION"));
    let branded = format!("{brand}{version}");
    let brand_budget = content_width.saturating_sub(1);
    let branded_display = truncate_cells_ascii(&branded, brand_budget);
    let left = format!(" {branded_display}");
    let mut brand_spans = if welcome_width(&branded) <= brand_budget {
        vec![
            Span::raw(" "),
            Span::styled(
                brand,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(version, Style::default().fg(Color::DarkGray)),
        ]
    } else {
        vec![
            Span::raw(" "),
            Span::styled(
                truncate_cells_ascii(&branded, content_width),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]
    };
    if width >= WELCOME_RIGHT_MIN_WIDTH {
        let right_cap =
            (content_width * 3 / 5).min(content_width.saturating_sub(welcome_width(&left) + 3));
        let right = welcome_right_segment(&banner.cwd, banner.git.as_ref(), right_cap);
        if let Some(padding) = welcome_right_alignment_padding(&left, &right, content_width, 3) {
            brand_spans.push(Span::raw(" ".repeat(padding)));
            if let Some(git) = &banner.git {
                let marker = if git.dirty { '✗' } else { '✓' };
                if let Some(body) = right.strip_suffix(marker) {
                    brand_spans.push(Span::styled(
                        body.to_string(),
                        Style::default().fg(Color::DarkGray),
                    ));
                    brand_spans.push(Span::styled(
                        marker.to_string(),
                        Style::default().fg(if git.dirty {
                            Color::Yellow
                        } else {
                            Color::Green
                        }),
                    ));
                } else {
                    brand_spans.push(Span::styled(right, Style::default().fg(Color::DarkGray)));
                }
            } else {
                brand_spans.push(Span::styled(right, Style::default().fg(Color::DarkGray)));
            }
        }
    }
    lines.push(Line::from(brand_spans));

    let rule_style = Style::default().fg(Color::DarkGray);
    let rule = format!(" {}", "─".repeat(width.saturating_sub(2)));
    lines.push(Line::from(Span::styled(rule.clone(), rule_style)));
    lines.push(welcome_fact_line(
        "Model",
        &banner.model,
        content_width,
        Style::default(),
    ));
    lines.push(welcome_fact_line(
        "Approval",
        &banner.approval,
        content_width,
        Style::default().fg(Color::Yellow),
    ));
    lines.push(Line::from(Span::styled(rule, rule_style)));
    lines.push(welcome_fact_line(
        "Tip",
        TIPS[banner.tip_index],
        content_width,
        Style::default().fg(Color::DarkGray),
    ));
    lines.push(Line::from(""));
}

fn queue_welcome_banner(state: &mut TuiState, banner: WelcomeBanner) {
    state.queue(Line_::Blank);
    state.queue(Line_::Banner(banner));
}

fn line_to_text(item: &Line_, width: u16) -> Text<'static> {
    let mut lines: Vec<Line<'static>> = Vec::new();
    match item {
        Line_::Banner(banner) => {
            push_welcome_banner_lines(&mut lines, banner, width);
        }
        Line_::TurnSep => {
            let sep: String = "─".repeat(60);
            lines.push(Line::from(Span::styled(
                sep,
                Style::default().fg(Color::Indexed(236)),
            )));
        }
        Line_::User(s) => {
            push_swim_markdown_card(
                &mut lines,
                "you",
                Color::Magenta,
                s,
                Style::default(),
                width,
            );
        }
        Line_::Assistant { text, dim_prefix } => {
            push_swim_markdown_card(
                &mut lines,
                "dext",
                if *dim_prefix {
                    Color::DarkGray
                } else {
                    Color::Blue
                },
                text,
                Style::default(),
                width,
            );
        }
        Line_::AnswerPart {
            text,
            first,
            last,
            dim_prefix,
            row_start,
            row_end,
            ..
        } => {
            let mut body = Vec::new();
            push_answer_part(&mut body, text, false, false, *dim_prefix, width);
            if *first {
                push_answer_part(&mut lines, "", true, false, *dim_prefix, width);
            }
            let end = row_end.unwrap_or(body.len()).min(body.len());
            lines.extend(body.into_iter().take(end).skip(*row_start));
            if *last {
                push_answer_part(&mut lines, "", false, true, *dim_prefix, width);
            }
        }
        Line_::RuntimeView {
            pack,
            title,
            markdown,
        } => {
            push_swim_markdown_card(
                &mut lines,
                &format!("{pack} · {title}"),
                Color::Cyan,
                markdown,
                Style::default(),
                width,
            );
        }
        Line_::Tool {
            call_tag,
            name,
            summary,
            ok,
            content,
            group_count,
            group_chunks,
            group_lines,
            duration_secs,
            denied,
            dim,
            density_rank,
            expanded,
        } => {
            push_density_separator(&mut lines, *density_rank, *group_count, width);
            let grouped = *group_count > 1;
            let repeated_read_dim = matches!(name.as_str(), "read_file") && grouped;
            let dim_style = if *dim || repeated_read_dim {
                Style::default().add_modifier(Modifier::DIM)
            } else {
                Style::default()
            };
            let (marker_text, marker_color) = if *denied {
                ("⊘ ", Color::DarkGray)
            } else {
                match ok {
                    None => ("◦ ", Color::DarkGray),
                    Some(true) => ("✓ ", Color::Green),
                    Some(false) => ("✗ ", Color::Red),
                }
            };
            let marker = Span::styled(
                marker_text.to_string(),
                Style::default().fg(marker_color).patch(dim_style),
            );
            let name_style = match ok {
                Some(false) => Style::default().fg(Color::Red),
                _ => Style::default().fg(Color::Cyan),
            }
            .patch(dim_style);

            let header_spans = vec![
                marker,
                Span::styled(
                    format!("{} ", call_tag),
                    Style::default().fg(Color::DarkGray).patch(dim_style),
                ),
                Span::styled(name.clone(), name_style),
            ];

            let summary_body = normalized_table_cell_text(tool_summary_body(name, summary));
            let mut body_spans = Vec::new();
            if !summary_body.is_empty() {
                body_spans.push(Span::raw(": "));
                body_spans.push(Span::styled(
                    summary_body.to_string(),
                    Style::default().fg(Color::DarkGray).patch(dim_style),
                ));
            }

            if matches!(ok, Some(true)) && !content.is_empty() && !grouped {
                let content_lines = content.lines().count();
                let result_tag = match name.as_str() {
                    "read_file" | "rg" | "fd" => format!(" ({} lines)", content_lines),
                    "write_file" | "edit_file" | "multi_edit" => {
                        let (added, removed) = count_diff_stats(content);
                        let hunks = content.lines().filter(|l| l.starts_with("@@")).count();
                        let mut tag = String::new();
                        if added > 0 || removed > 0 {
                            tag = format!(" +{} −{}", added, removed);
                        }
                        if hunks > 0 {
                            tag = format!(
                                "{} ({} hunk{})",
                                tag,
                                hunks,
                                if hunks > 1 { "s" } else { "" }
                            );
                        }
                        tag
                    }
                    _ => String::new(),
                };
                if !result_tag.is_empty() {
                    body_spans.push(Span::styled(
                        result_tag,
                        Style::default().fg(Color::DarkGray),
                    ));
                }
            }

            if *denied {
                body_spans.push(Span::styled(
                    " denied".to_string(),
                    Style::default().fg(Color::DarkGray),
                ));
            } else if *duration_secs > 0 {
                let dur_str = format_duration(*duration_secs);
                let is_timeout = matches!(name.as_str(), "bash")
                    && matches!(ok, Some(false))
                    && content.contains("timed out");
                if is_timeout {
                    body_spans.push(Span::styled(
                        format!(" ⏱ timed out at {dur_str}"),
                        Style::default().fg(Color::Yellow),
                    ));
                } else {
                    body_spans.push(Span::styled(
                        format!("  ·  {dur_str}"),
                        Style::default().fg(Color::DarkGray),
                    ));
                }
            }

            push_wrapped_spans_with_prefix(
                &mut lines,
                header_spans,
                vec![Span::styled(
                    "  ".to_string(),
                    Style::default().patch(dim_style),
                )],
                body_spans,
                width,
            );

            let is_mutating_diff =
                matches!(name.as_str(), "write_file" | "edit_file" | "multi_edit");
            if is_mutating_diff
                && !grouped
                && let Some(path) = extract_path_from_summary(summary)
            {
                lines.push(Line::from(vec![
                    Span::styled("  ↳ ", Style::default().fg(Color::DarkGray)),
                    Span::styled(short_path(&path), Style::default().fg(Color::DarkGray)),
                ]));
            }
            if is_mutating_diff && matches!(ok, Some(true)) && !content.is_empty() && !grouped {
                let funcs = extract_hunk_function_names(content);
                for func in funcs.iter().take(2) {
                    lines.push(Line::from(vec![
                        Span::styled("  └ ", Style::default().fg(Color::DarkGray)),
                        Span::styled(
                            func.clone(),
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::ITALIC),
                        ),
                    ]));
                }
            }

            if grouped {
                let repeated_note = if repeated_read_dim {
                    " · repeated read dimmed"
                } else {
                    ""
                };
                lines.push(Line::from(vec![Span::styled(
                    format!(
                        "  ↳ {group_count} calls · {group_lines} lines{repeated_note} · Ctrl+O"
                    ),
                    Style::default().fg(Color::DarkGray),
                )]));
            }
            if *expanded {
                render_tool_content_body(
                    &mut lines,
                    name,
                    content,
                    group_chunks,
                    grouped,
                    usize::MAX,
                    width,
                );
                lines.push(Line::from(Span::styled(
                    "  Ctrl+O collapse",
                    Style::default().fg(Color::DarkGray),
                )));
            } else if is_mutating_diff && matches!(ok, Some(true)) && !content.is_empty() {
                let remaining = push_diff_preview(&mut lines, content, 8, width);
                if remaining > 0 {
                    lines.push(Line::from(vec![Span::styled(
                        format!("  +{remaining} lines hidden · Ctrl+O"),
                        Style::default().fg(Color::DarkGray),
                    )]));
                }
            } else if is_mutating_diff && matches!(ok, Some(false)) {
                let stripped = strip_content_line_numbers(content);
                for raw in stripped.lines().take(COLLAPSED_PREVIEW_LINES) {
                    push_prefixed_wrapped_line(
                        &mut lines,
                        "│ ",
                        Style::default().fg(Color::Red),
                        raw,
                        Style::default().fg(Color::Red),
                        width,
                    );
                }
                let remaining = stripped
                    .lines()
                    .count()
                    .saturating_sub(COLLAPSED_PREVIEW_LINES);
                if remaining > 0 {
                    lines.push(Line::from(vec![Span::styled(
                        format!("  ⎯ {remaining} more lines hidden · Ctrl+O"),
                        Style::default().fg(Color::DarkGray),
                    )]));
                }
            } else if matches!(ok, Some(false)) && !content.is_empty() {
                let stripped = strip_content_line_numbers(content);
                let error_lines: Vec<&str> = stripped
                    .lines()
                    .filter(|l| {
                        l.starts_with("error")
                            || l.contains("error[E")
                            || l.starts_with("Error")
                            || l.contains("→ ")
                    })
                    .take(COLLAPSED_PREVIEW_LINES + 2)
                    .collect();
                if error_lines.is_empty() {
                    for raw in stripped.lines().take(COLLAPSED_PREVIEW_LINES) {
                        push_prefixed_wrapped_line(
                            &mut lines,
                            "│ ",
                            Style::default().fg(Color::DarkGray),
                            raw,
                            Style::default().fg(Color::Red),
                            width,
                        );
                    }
                } else {
                    for raw in &error_lines {
                        let style = if raw.starts_with("error") || raw.contains("error[E") {
                            Style::default().fg(Color::Red)
                        } else if raw.contains("→ ") {
                            Style::default().fg(Color::Yellow)
                        } else {
                            Style::default().fg(Color::Red)
                        };
                        push_prefixed_wrapped_line(
                            &mut lines,
                            "   ",
                            Style::default(),
                            raw,
                            style,
                            width,
                        );
                    }
                    let remaining = stripped.lines().count().saturating_sub(error_lines.len());
                    if remaining > 0 {
                        lines.push(Line::from(vec![Span::styled(
                            format!("  ⎯ {remaining} more lines hidden · Ctrl+O"),
                            Style::default().fg(Color::DarkGray),
                        )]));
                    }
                }
            } else {
                let stripped = if name == "rg" {
                    rg_display_content(content)
                } else {
                    strip_content_line_numbers(content)
                };
                let total_lines = stripped.lines().count();
                if total_lines > COLLAPSED_PREVIEW_LINES {
                    if looks_like_markdownish_tool_content(name, &stripped) {
                        let preview = stripped
                            .lines()
                            .take(COLLAPSED_PREVIEW_LINES)
                            .collect::<Vec<_>>()
                            .join("\n");
                        push_prefixed_text(
                            &mut lines,
                            Text::from(collect_wrapped_lines(
                                &markdown_text(
                                    &preview,
                                    Style::default().fg(Color::Gray),
                                    width.saturating_sub(2).max(1),
                                ),
                                width.saturating_sub(2).max(1),
                            )),
                            "│ ",
                            Style::default().fg(Color::DarkGray),
                            width,
                        );
                    } else {
                        for raw in stripped.lines().take(COLLAPSED_PREVIEW_LINES) {
                            push_prefixed_wrapped_line(
                                &mut lines,
                                "│ ",
                                Style::default().fg(Color::DarkGray),
                                raw,
                                Style::default().fg(Color::DarkGray),
                                width,
                            );
                        }
                    }
                    let remaining = total_lines.saturating_sub(COLLAPSED_PREVIEW_LINES);
                    lines.push(Line::from(vec![Span::styled(
                        format!("  +{remaining} lines hidden · Ctrl+O"),
                        Style::default().fg(Color::DarkGray),
                    )]));
                }
            }
            if is_mutating_diff && matches!(ok, Some(false)) {
                lines.push(Line::from(vec![
                    Span::styled("  atomicity  ", Style::default().fg(Color::DarkGray)),
                    Span::styled(
                        "no edits applied",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            }
        }
        Line_::PermissionResult {
            command,
            approved,
            always,
        } => {
            let marker = if *approved { "✓" } else { "✗" };
            let color = if *approved { Color::Green } else { Color::Red };
            let verdict = if *approved {
                if *always {
                    "approved (always)"
                } else {
                    "approved (once)"
                }
            } else {
                "denied"
            };
            lines.push(Line::from(vec![
                Span::styled(format!("{marker} "), Style::default().fg(color)),
                Span::styled(verdict.to_string(), Style::default().fg(color)),
                Span::styled(" · ".to_string(), Style::default().fg(Color::DarkGray)),
                Span::styled(command.clone(), Style::default().fg(Color::DarkGray)),
            ]));
        }
        Line_::LocalAuth { tool, message } => {
            push_prefixed_wrapped_line(
                &mut lines,
                "🔐 ",
                Style::default().fg(Color::Yellow),
                &format!("local auth for {tool}: {message}"),
                Style::default().fg(Color::Yellow),
                width,
            );
        }
        Line_::Slash(s) => {
            let normalized = normalize_display_line_breaks(s);
            for seg in normalized.split('\n') {
                lines.push(Line::from(ansi_to_spans(seg)));
            }
        }
        Line_::Info(s) => {
            let trimmed = s.trim_start();
            if let Some(rest) = trimmed.strip_prefix("[sub]") {
                for seg in rest.trim_start().split('\n') {
                    lines.push(Line::from(vec![
                        Span::styled("⋮ ", Style::default().fg(Color::DarkGray)),
                        Span::styled(
                            "sub ",
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::ITALIC),
                        ),
                        Span::styled(
                            seg.to_string(),
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::ITALIC),
                        ),
                    ]));
                }
            } else if trimmed.starts_with("[phase:") {
                if let Some(label) = phase_status_text(trimmed) {
                    lines.push(Line::from(vec![Span::styled(
                        label,
                        Style::default()
                            .fg(Color::Indexed(242))
                            .add_modifier(Modifier::ITALIC),
                    )]));
                }
            } else if trimmed.starts_with("[objective:") {
                if let Some(label) = objective_status_text(trimmed) {
                    let style = Style::default()
                        .fg(Color::Indexed(242))
                        .add_modifier(Modifier::ITALIC);
                    for line in label.lines() {
                        lines.push(Line::from(vec![Span::styled(line.to_string(), style)]));
                    }
                }
            } else if trimmed.starts_with("* provider '") && trimmed.contains(" models:") {
                let body = trimmed.trim_start_matches("* ");
                lines.push(Line::from(vec![
                    Span::styled("★ ", Style::default().fg(Color::Green)),
                    Span::styled(
                        body.to_string(),
                        Style::default()
                            .fg(Color::LightBlue)
                            .add_modifier(Modifier::BOLD),
                    ),
                ]));
            } else if trimmed.starts_with("provider '") && trimmed.contains(" models:") {
                lines.push(Line::from(vec![Span::styled(
                    format!("• {trimmed}"),
                    Style::default()
                        .fg(Color::LightBlue)
                        .add_modifier(Modifier::BOLD),
                )]));
            } else if has_ansi(s) {
                // List output (packs/sessions/shelves) styled with ANSI codes:
                // render as styled spans without the dim-italic bullet treatment.
                let normalized = normalize_display_line_breaks(s);
                for seg in normalized.split('\n') {
                    lines.push(Line::from(ansi_to_spans(seg)));
                }
            } else {
                let sanitized = sanitize_display_text(s);
                for seg in sanitized.split('\n') {
                    lines.push(Line::from(vec![
                        Span::styled("• ", Style::default().fg(Color::DarkGray)),
                        Span::styled(
                            seg.to_string(),
                            Style::default()
                                .fg(Color::DarkGray)
                                .add_modifier(Modifier::ITALIC),
                        ),
                    ]));
                }
            }
        }
        Line_::Warn(s) => {
            let sanitized = sanitize_display_text(s);
            let friendlier = if sanitized.contains("runtime guidance:")
                && sanitized.contains("objective checkpoints still look unresolved")
            {
                let items = sanitized.rsplit(": ").next().unwrap_or(sanitized.as_str());
                format!("objective not verified yet — run tests? ({})", items.trim())
            } else {
                sanitized
            };
            for (index, seg) in friendlier.split('\n').enumerate() {
                lines.push(Line::from(vec![
                    Span::styled(
                        if index == 0 { "⚠ " } else { "  " },
                        Style::default().fg(Color::Yellow),
                    ),
                    Span::styled(seg.to_string(), Style::default().fg(Color::Yellow)),
                ]));
            }
        }
        Line_::Error(s) => {
            let sanitized = sanitize_display_text(s);
            for (index, seg) in sanitized.split('\n').enumerate() {
                lines.push(Line::from(vec![
                    Span::styled(
                        if index == 0 { "✗ " } else { "  " },
                        Style::default().fg(Color::Red),
                    ),
                    Span::styled(seg.to_string(), Style::default().fg(Color::Red)),
                ]));
            }
        }
        Line_::Retry(s) => {
            lines.push(Line::from(vec![
                Span::styled("↺ ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    sanitize_display_text(s),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                ),
            ]));
        }
        Line_::Steering(s) => {
            let sanitized = sanitize_display_text(s);
            let theme = tui_theme();
            let body_style = Style::default()
                .fg(theme.steering_fg)
                .bg(theme.steering_bg)
                .add_modifier(Modifier::ITALIC);
            let gutter_style = Style::default()
                .fg(theme.steering_gutter)
                .bg(theme.steering_bg)
                .add_modifier(Modifier::BOLD);
            push_prefixed_wrapped_line(
                &mut lines,
                "┃ ",
                gutter_style,
                &sanitized,
                body_style,
                width,
            );
        }
        Line_::SteeringDelivered { messages, preview } => {
            let noun = if *messages == 1 {
                "message"
            } else {
                "messages"
            };
            lines.push(Line::from(vec![
                Span::styled("↳ ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!(
                        "Queued for next response: {messages} {noun} — {}",
                        sanitize_display_text(preview)
                    ),
                    Style::default()
                        .fg(Color::Indexed(242))
                        .add_modifier(Modifier::ITALIC),
                ),
            ]));
        }
        Line_::ThinkingGap { .. } | Line_::AnswerGap { .. } => lines.push(Line::from("")),
        Line_::ThinkingUnit {
            text,
            section_start,
            ..
        } => lines.extend(render_thinking_unit(text, *section_start, width)),
        Line_::Blank => lines.push(Line::from("")),
    }
    Text::from(lines)
}

fn rg_display_content(content: &str) -> String {
    let sanitized = sanitize_display_text(content);
    let mut out = String::new();
    for (idx, raw) in sanitized.lines().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str(&middle_truncate_rg_line(raw, RG_LINE_TRUNCATE_CELLS));
    }
    if sanitized.ends_with('\n') {
        out.push('\n');
    }
    out
}

fn middle_truncate_rg_line(line: &str, max_cells: usize) -> String {
    if text_width(line) <= max_cells || max_cells < 32 {
        return line.to_string();
    }
    let marker = " … ";
    let marker_width = text_width(marker);
    let target = max_cells.saturating_sub(marker_width);
    let left_target = target / 2;
    let right_target = target.saturating_sub(left_target);
    let clusters = display_clusters(line);
    let mut left = String::new();
    let mut left_cells = 0usize;
    for c in &clusters {
        if left_cells + c.width > left_target {
            break;
        }
        left.push_str(&line[c.byte_start..c.byte_start + c.byte_len]);
        left_cells += c.width;
    }
    let mut right_parts: Vec<&str> = Vec::new();
    let mut right_cells = 0usize;
    for c in clusters.iter().rev() {
        if right_cells + c.width > right_target {
            break;
        }
        right_parts.push(&line[c.byte_start..c.byte_start + c.byte_len]);
        right_cells += c.width;
    }
    right_parts.reverse();
    let right: String = right_parts.join("");
    format!("{left}{marker}{right}")
}

fn render_tool_content_body(
    lines: &mut Vec<Line<'static>>,
    name: &str,
    content: &str,
    group_chunks: &[ToolChunk],
    grouped: bool,
    max_diff_lines: usize,
    width: u16,
) {
    if grouped {
        for (i, chunk) in group_chunks.iter().enumerate() {
            if i > 0 {
                lines.push(Line::from(""));
            }
            lines.push(Line::from(vec![
                Span::styled("│ ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    format!("{} chunk {}: {}", chunk.call_tag, i + 1, chunk.summary),
                    Style::default().fg(Color::DarkGray),
                ),
            ]));
            render_tool_content_body(
                lines,
                name,
                &chunk.content,
                &[],
                false,
                max_diff_lines,
                width,
            );
        }
        return;
    }

    let stripped = if name == "rg" {
        rg_display_content(content)
    } else {
        strip_content_line_numbers(content)
    };
    if matches!(name, "write_file" | "edit_file" | "multi_edit") {
        let remaining = push_diff_preview(lines, &stripped, max_diff_lines, width);
        let _ = remaining;
    } else if looks_like_markdownish_tool_content(name, &stripped) {
        push_prefixed_text(
            lines,
            Text::from(collect_wrapped_lines(
                &markdown_text(
                    &stripped,
                    Style::default().fg(Color::Gray),
                    width.saturating_sub(2).max(1),
                ),
                width.saturating_sub(2).max(1),
            )),
            "│ ",
            Style::default().fg(Color::DarkGray),
            width,
        );
    } else {
        for raw in stripped.lines() {
            push_prefixed_wrapped_line(
                lines,
                "│ ",
                Style::default().fg(Color::DarkGray),
                raw,
                Style::default().fg(Color::DarkGray),
                width,
            );
        }
    }
}

fn borrowed_text_lines<'a>(text: &'a Text<'_>, line_start: usize, line_end: usize) -> Text<'a> {
    Text {
        alignment: text.alignment,
        style: text.style,
        lines: text.lines[line_start..line_end]
            .iter()
            .map(|line| Line {
                style: line.style,
                alignment: line.alignment,
                spans: line
                    .spans
                    .iter()
                    .map(|span| Span::styled(span.content.as_ref(), span.style))
                    .collect(),
            })
            .collect(),
    }
}

fn text_visual_height(text: &Text, width: u16) -> u16 {
    let borrowed = borrowed_text_lines(text, 0, text.lines.len());
    Paragraph::new(borrowed)
        .wrap(Wrap { trim: false })
        .line_count(width.max(1))
        .clamp(1, u16::MAX as usize) as u16
}

fn text_render_weight(text: &Text<'_>) -> usize {
    text.lines.iter().fold(0usize, |weight, line| {
        line.spans.iter().fold(
            weight.saturating_add(std::mem::size_of::<Line<'static>>()),
            |weight, span| {
                weight
                    .saturating_add(std::mem::size_of::<Span<'static>>())
                    .saturating_add(span.content.len())
            },
        )
    })
}

fn clear_render_cache(state: &mut TuiState) {
    state.render_cache.clear();
    state.render_cache_weight = 0;
}

fn cached_transcript_render(
    state: &mut TuiState,
    item: &Line_,
    width: u16,
) -> (Text<'static>, u16) {
    let render_width = transcript_render_width(width);
    let key = line_cache_key(item);
    if state.render_cache.len() >= RENDER_CACHE_MAX_ENTRIES
        && !state.render_cache.contains_key(&key)
    {
        clear_render_cache(state);
    }
    if let Some(cached) = state
        .render_cache
        .get(&key)
        .and_then(|entry| entry.renders.get(&render_width))
    {
        return (cached.text.clone(), cached.height);
    }

    if let Some(entry) = state.render_cache.get_mut(&key)
        && entry.renders.len() >= RENDER_CACHE_MAX_WIDTHS_PER_ENTRY
    {
        let removed_weight = entry.renders.drain().fold(0usize, |weight, (_, cached)| {
            weight.saturating_add(cached.weight)
        });
        state.render_cache_weight = state.render_cache_weight.saturating_sub(removed_weight);
    }

    let text_width = if matches!(item, Line_::Banner(_)) {
        width.max(1)
    } else {
        render_width
    };
    let text = line_to_text(item, text_width);
    let height = text_visual_height(&text, render_width);
    let weight = text_render_weight(&text);
    if weight <= RENDER_CACHE_MAX_BYTES {
        if state.render_cache_weight.saturating_add(weight) > RENDER_CACHE_MAX_BYTES {
            clear_render_cache(state);
        }
        state
            .render_cache
            .entry(key)
            .or_insert_with(|| CachedTranscriptRender {
                renders: HashMap::new(),
            })
            .renders
            .insert(
                render_width,
                CachedTranscriptVariant {
                    text: text.clone(),
                    height,
                    weight,
                },
            );
        state.render_cache_weight = state.render_cache_weight.saturating_add(weight);
    }

    (text, height)
}

fn sync_last_expandable(state: &mut TuiState, items: &[Line_]) {
    // Sync last_expandable with the final Tool block — groups expand into
    // per-chunk output; singles keep their single-content expansion.
    for item in items.iter().rev() {
        if let Line_::Tool {
            name,
            content,
            group_count,
            expanded,
            ..
        } = item
        {
            state.last_expandable = if *group_count > 1 || content_has_more_than_preview(content) {
                Some(ExpandableBlock {
                    name: name.clone(),
                    expanded: *expanded,
                })
            } else {
                None
            };
            break;
        }
    }
}

fn next_transcript_tint(item: &Line_, tool_tint_parity: &mut bool) -> Option<Color> {
    match item {
        Line_::Tool {
            name, group_count, ..
        } => {
            let on = *tool_tint_parity;
            *tool_tint_parity = !*tool_tint_parity;
            if *name == "read_file" && *group_count > 1 {
                return Some(Color::Indexed(235));
            }
            if on { Some(Color::Indexed(236)) } else { None }
        }
        _ => None,
    }
}

struct PreparedTranscriptRender {
    text: Arc<Text<'static>>,
    line_start: usize,
    line_end: usize,
    scroll: u16,
    height: u16,
    tint_bg: Option<Color>,
}

fn render_prepared_transcript(
    buf: &mut ratatui::buffer::Buffer,
    items: Vec<PreparedTranscriptRender>,
    render_width: u16,
    top_padding: u16,
) {
    let mut y = buf.area.y.saturating_add(top_padding.min(buf.area.height));
    for item in items {
        let area = Rect {
            y,
            width: render_width.min(buf.area.width),
            height: item.height,
            ..buf.area
        };
        let text = borrowed_text_lines(item.text.as_ref(), item.line_start, item.line_end);
        let para = Paragraph::new(text)
            .wrap(Wrap { trim: false })
            .scroll((item.scroll, 0));
        Widget::render(para, area, buf);
        if let Some(bg) = item.tint_bg {
            for row in area.top()..area.bottom() {
                for x in area.left()..area.right() {
                    let cell = &mut buf[(x, row)];
                    if cell.bg == Color::Reset {
                        cell.bg = bg;
                    }
                }
            }
        }
        y = y.saturating_add(item.height);
    }
}

fn insert_prepared_transcript<B: Backend>(
    terminal: &mut Terminal<B>,
    items: Vec<PreparedTranscriptRender>,
    render_width: u16,
    height: u16,
) -> Result<(), B::Error> {
    terminal.insert_before(height, move |buf| {
        render_prepared_transcript(buf, items, render_width, 0);
    })?;
    Ok(())
}

fn flush_prepared_transcript<B: Backend>(
    terminal: &mut Terminal<B>,
    items: &mut Vec<PreparedTranscriptRender>,
    render_width: u16,
    height: &mut u16,
) -> Result<(), B::Error> {
    if items.is_empty() {
        return Ok(());
    }
    let chunk_height = std::mem::take(height);
    insert_prepared_transcript(terminal, std::mem::take(items), render_width, chunk_height)
}

fn insert_transcript_items<B: Backend>(
    terminal: &mut Terminal<B>,
    state: &mut TuiState,
    items: &[Line_],
    width: u16,
    chunk_rows: u16,
    tool_tint_parity: &mut bool,
) -> Result<(), B::Error> {
    if items.is_empty() {
        return Ok(());
    }

    let render_width = transcript_render_width(width);
    let mut chunk = Vec::new();
    let mut chunk_height = 0u16;

    for item in items {
        let (text, height) = cached_transcript_render(state, item, width);
        let tint_bg = match item {
            Line_::ThinkingUnit { .. } => Some(thinking_bg()),
            Line_::Steering(_) => Some(steering_bg()),
            _ => next_transcript_tint(item, tool_tint_parity),
        };
        let text = Arc::new(text);
        if height <= chunk_rows {
            if chunk_height.saturating_add(height) > chunk_rows {
                flush_prepared_transcript(terminal, &mut chunk, render_width, &mut chunk_height)?;
            }
            chunk.push(PreparedTranscriptRender {
                line_start: 0,
                line_end: text.lines.len(),
                text,
                scroll: 0,
                height,
                tint_bg,
            });
            chunk_height = chunk_height.saturating_add(height);
            if chunk_height >= chunk_rows {
                flush_prepared_transcript(terminal, &mut chunk, render_width, &mut chunk_height)?;
            }
            continue;
        }

        if text.lines.is_empty() {
            if chunk_height >= chunk_rows {
                flush_prepared_transcript(terminal, &mut chunk, render_width, &mut chunk_height)?;
            }
            chunk.push(PreparedTranscriptRender {
                text,
                line_start: 0,
                line_end: 0,
                scroll: 0,
                height: 1,
                tint_bg,
            });
            chunk_height = chunk_height.saturating_add(1);
            continue;
        }

        for line_index in 0..text.lines.len() {
            let line_text = borrowed_text_lines(text.as_ref(), line_index, line_index + 1);
            let line_height = text_visual_height(&line_text, render_width);
            let mut scroll = 0u16;
            while scroll < line_height {
                if chunk_height >= chunk_rows {
                    flush_prepared_transcript(
                        terminal,
                        &mut chunk,
                        render_width,
                        &mut chunk_height,
                    )?;
                }
                let segment_height = line_height
                    .saturating_sub(scroll)
                    .min(chunk_rows.saturating_sub(chunk_height));
                chunk.push(PreparedTranscriptRender {
                    text: text.clone(),
                    line_start: line_index,
                    line_end: line_index + 1,
                    scroll,
                    height: segment_height,
                    tint_bg,
                });
                chunk_height = chunk_height.saturating_add(segment_height);
                scroll = scroll.saturating_add(segment_height);
            }
        }
    }

    flush_prepared_transcript(terminal, &mut chunk, render_width, &mut chunk_height)
}

struct ReplayBackend<B> {
    inner: B,
    resetting: bool,
    replay_size: Option<ratatui::layout::Size>,
    tearing_down: bool,
}

impl<B> ReplayBackend<B> {
    fn new(inner: B) -> Self {
        Self {
            inner,
            resetting: false,
            replay_size: None,
            tearing_down: false,
        }
    }
}

impl<B: Backend> Backend for ReplayBackend<B> {
    type Error = B::Error;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), B::Error>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        self.inner.draw(content)
    }

    fn append_lines(&mut self, n: u16) -> Result<(), B::Error> {
        if self.resetting {
            Ok(())
        } else {
            self.inner.append_lines(n)
        }
    }

    fn hide_cursor(&mut self) -> Result<(), B::Error> {
        self.inner.hide_cursor()
    }
    fn show_cursor(&mut self) -> Result<(), B::Error> {
        if self.tearing_down {
            Ok(())
        } else {
            self.inner.show_cursor()
        }
    }

    fn get_cursor_position(&mut self) -> Result<ratatui::layout::Position, B::Error> {
        if self.resetting {
            Ok(ratatui::layout::Position::ORIGIN)
        } else {
            self.inner.get_cursor_position()
        }
    }

    fn set_cursor_position<P: Into<ratatui::layout::Position>>(
        &mut self,
        position: P,
    ) -> Result<(), B::Error> {
        self.inner.set_cursor_position(position)
    }

    fn save_cursor_position(&mut self) -> Result<bool, B::Error> {
        self.inner.save_cursor_position()
    }
    fn restore_cursor_position(&mut self) -> Result<(), B::Error> {
        self.inner.restore_cursor_position()
    }
    fn clear(&mut self) -> Result<(), B::Error> {
        self.inner.clear()
    }
    fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> Result<(), B::Error> {
        if self.resetting && clear_type == ratatui::backend::ClearType::AfterCursor {
            Ok(())
        } else {
            self.inner.clear_region(clear_type)
        }
    }
    fn size(&self) -> Result<ratatui::layout::Size, B::Error> {
        match self.replay_size {
            Some(size) => Ok(size),
            None => self.inner.size(),
        }
    }
    fn window_size(&mut self) -> Result<ratatui::backend::WindowSize, B::Error> {
        self.inner.window_size()
    }
    fn flush(&mut self) -> Result<(), B::Error> {
        self.inner.flush()
    }
}

fn reset_transcript_viewport<B: Backend>(
    terminal: &mut Terminal<ReplayBackend<B>>,
) -> Result<(), B::Error> {
    let size = terminal.size()?;
    terminal.set_cursor_position(ratatui::layout::Position::ORIGIN)?;
    terminal
        .backend_mut()
        .clear_region(ratatui::backend::ClearType::All)?;
    // After the owned display clear, resize can reanchor at the known origin without
    // querying the input reader or appending reservation lines into scrollback.
    terminal.backend_mut().resetting = true;
    let resized = terminal.resize(size.into());
    terminal.backend_mut().resetting = false;
    resized?;
    terminal.swap_buffers();
    terminal.swap_buffers();
    terminal.backend_mut().flush()
}

fn with_transcript_replay_geometry<B: Backend>(
    terminal: &mut Terminal<ReplayBackend<B>>,
    state: &mut TuiState,
    width: u16,
    replay: impl FnOnce(&mut Terminal<ReplayBackend<B>>, &mut TuiState, u16) -> Result<(), B::Error>,
) -> Result<(), B::Error> {
    let size = terminal.size()?;
    if size.width == 0
        || size.height == 0
        || width == 0
        || transcript_pane_width(size.width, size.height, state) != width
    {
        state.transcript_needs_rebuild = true;
        return Ok(());
    }
    // Once clear/purge begins, a later OS resize must not defer the paired replay.
    terminal.backend_mut().replay_size = Some(size);
    let result = replay(terminal, state, width);
    terminal.backend_mut().replay_size = None;
    if result.is_err() {
        state.transcript_needs_rebuild = true;
    }
    result
}

#[cfg(test)]
fn rebuild_transcript_from_origin(
    terminal: &mut Terminal<ReplayBackend<ratatui::backend::TestBackend>>,
    state: &mut TuiState,
    width: u16,
) -> Result<(), std::convert::Infallible> {
    with_transcript_replay_geometry(terminal, state, width, |terminal, state, width| {
        reset_transcript_viewport(terminal)?;
        let size = terminal.size()?;
        // A fresh test surface models the production clear-then-scrollback-purge sequence.
        terminal.backend_mut().inner = ratatui::backend::TestBackend::new(size.width, size.height);
        rebuild_transcript(terminal, state, width)
    })
}

fn purge_and_rebuild_transcript_inner<W: Write>(
    terminal: &mut Terminal<ReplayBackend<CrosstermBackend<W>>>,
    state: &mut TuiState,
    width: u16,
) -> io::Result<()> {
    with_transcript_replay_geometry(terminal, state, width, |terminal, state, width| {
        reset_transcript_viewport(terminal)?;
        crossterm::execute!(
            terminal.backend_mut().inner,
            CrosstermClear(CrosstermClearType::Purge)
        )?;
        rebuild_transcript(terminal, state, width)
    })
}

fn purge_and_rebuild_transcript<W: Write>(
    terminal: &mut Terminal<ReplayBackend<CrosstermBackend<W>>>,
    state: &mut TuiState,
    width: u16,
) -> io::Result<()> {
    synchronized_update(terminal, |terminal| {
        purge_and_rebuild_transcript_inner(terminal, state, width)
    })
}

fn synchronized_update<W: Write>(
    terminal: &mut Terminal<ReplayBackend<CrosstermBackend<W>>>,
    update: impl FnOnce(&mut Terminal<ReplayBackend<CrosstermBackend<W>>>) -> io::Result<()>,
) -> io::Result<()> {
    // Arm cleanup before writing: even a failed flush can have delivered Begin.
    crate::session::mark_tui_synchronized_update(true);
    crossterm::execute!(terminal.backend_mut().inner, BeginSynchronizedUpdate)?;
    let result = update(terminal);
    let end = crossterm::execute!(terminal.backend_mut().inner, EndSynchronizedUpdate);
    if end.is_ok() {
        crate::session::mark_tui_synchronized_update(false);
    }
    result.and(end)
}

fn rebuild_transcript<B: Backend>(
    terminal: &mut Terminal<B>,
    state: &mut TuiState,
    width: u16,
) -> Result<(), B::Error> {
    let Some(chunk_rows) = renderable_transcript_chunk_rows(terminal, state, width)? else {
        state.transcript_needs_rebuild = true;
        return Ok(());
    };

    // mem::take avoids cloning a potentially large transcript during explicit
    // expand/collapse and error-recovery rebuilds. Nothing in the insert path
    // reads state.transcript, so loaning it out is safe.
    let items = std::mem::take(&mut state.transcript);
    sync_last_expandable(state, &items);
    let mut tool_tint_parity = false;
    let rebuild_result = insert_transcript_items(
        terminal,
        state,
        &items,
        width,
        chunk_rows,
        &mut tool_tint_parity,
    );
    state.transcript = items;
    match rebuild_result {
        Ok(()) => {
            state.tool_tint_parity = tool_tint_parity;
            state.transcript_rendered_width = width;
            state.transcript_needs_rebuild = false;
            Ok(())
        }
        Err(err) => {
            state.transcript_needs_rebuild = true;
            Err(err)
        }
    }
}

fn transcript_pane_width(area_width: u16, area_height: u16, state: &TuiState) -> u16 {
    compute_layout(Rect::new(0, 0, area_width, area_height), state)
        .transcript_area
        .width
}

fn renderable_transcript_chunk_rows<B: Backend>(
    terminal: &mut Terminal<B>,
    state: &TuiState,
    expected_width: u16,
) -> Result<Option<u16>, B::Error> {
    if transcript_chunk_rows(terminal, state, expected_width)?.is_none() {
        return Ok(None);
    }
    terminal.autoresize()?;
    transcript_chunk_rows(terminal, state, expected_width)
}

fn transcript_chunk_rows<B: Backend>(
    terminal: &Terminal<B>,
    state: &TuiState,
    expected_width: u16,
) -> Result<Option<u16>, B::Error> {
    let size = terminal.size()?;
    let current_width = transcript_pane_width(size.width, size.height, state);
    if size.width == 0 || size.height == 0 || current_width == 0 || current_width != expected_width
    {
        return Ok(None);
    }
    Ok(Some(size.height))
}

fn terminal_has_render_area<B: Backend>(terminal: &Terminal<B>) -> Result<bool, B::Error> {
    let size = terminal.size()?;
    Ok(size.width > 0 && size.height > 0)
}

fn current_transcript_pane_width<B: Backend>(
    terminal: &mut Terminal<B>,
    state: &TuiState,
) -> Result<u16, B::Error> {
    let size = terminal.size()?;
    if size.width == 0 || size.height == 0 {
        return Ok(0);
    }
    Ok(transcript_pane_width(size.width, size.height, state))
}

fn transcript_requires_rebuild(state: &TuiState, width: u16) -> bool {
    width > 0
        && (state.transcript_needs_rebuild
            || (!state.transcript.is_empty() && state.transcript_rendered_width != width))
}

fn flush_pending_insert<B: Backend>(
    terminal: &mut Terminal<B>,
    state: &mut TuiState,
    width: u16,
) -> Result<(), B::Error> {
    if renderable_transcript_chunk_rows(terminal, state, width)?.is_none() {
        return Ok(());
    }

    if !state.prepared_insert_retry.is_empty() {
        let mut retry = std::mem::take(&mut state.prepared_insert_retry);
        match flush_prepared_items(terminal, state, &mut retry, width) {
            Ok(true) => {}
            Ok(false) => {
                state.prepared_insert_retry = retry;
                return Ok(());
            }
            Err(err) => {
                state.prepared_insert_retry = retry;
                return Err(err);
            }
        }
    }

    let mut items = std::mem::take(&mut state.pending_insert);
    prepare_pending_items(state, &mut items);
    match flush_prepared_items(terminal, state, &mut items, width) {
        Ok(true) => Ok(()),
        Ok(false) => {
            state.prepared_insert_retry = items;
            Ok(())
        }
        Err(err) => {
            state.prepared_insert_retry = items;
            Err(err)
        }
    }
}

fn consolidate_progressive_answer_parts(items: Vec<Line_>) -> Vec<Line_> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        if let Line_::AnswerPart {
            block_id,
            text,
            first: false,
            last,
            dim_prefix,
            row_start,
            row_end,
        } = &item
            && let Some(Line_::AnswerPart {
                block_id: previous_id,
                text: previous_text,
                last: previous_last,
                dim_prefix: previous_dim,
                row_start: _,
                row_end: previous_end,
                ..
            }) = out.last_mut()
            && *previous_id == *block_id
            && *previous_dim == *dim_prefix
            && !*previous_last
            && *previous_end == Some(*row_start)
            && text.starts_with(previous_text.as_str())
        {
            previous_text.clone_from(text);
            *previous_end = *row_end;
            *previous_last = *last;
        } else {
            out.push(item);
        }
    }
    out
}

fn prepare_pending_items(state: &mut TuiState, items: &mut Vec<Line_>) {
    *items = consolidate_progressive_answer_parts(std::mem::take(items));
    *items = merge_consecutive_tools(std::mem::take(items));
    mark_retry_cycles(items);
    // Inline viewport output is real terminal scrollback: already-inserted lines cannot be
    // rewritten without appending another copy of the transcript. Keep grouping within the
    // current flush batch only; never merge new tool output into historical scrollback.
    let start_rank = state
        .transcript
        .iter()
        .rev()
        .find_map(|item| match item {
            Line_::Tool {
                density_rank,
                group_count,
                ..
            } => Some(density_rank.saturating_add(group_count.saturating_sub(1))),
            _ => None,
        })
        .unwrap_or(0);
    set_tool_density_ranks(items, start_rank);
    let expansion_active = state.last_expandable.as_ref().is_some_and(|b| b.expanded);
    if !expansion_active {
        sync_last_expandable(state, items);
    }
}

fn flush_prepared_items<B: Backend>(
    terminal: &mut Terminal<B>,
    state: &mut TuiState,
    items: &mut Vec<Line_>,
    width: u16,
) -> Result<bool, B::Error> {
    let Some(chunk_rows) = renderable_transcript_chunk_rows(terminal, state, width)? else {
        return Ok(false);
    };

    if items.is_empty() {
        return Ok(true);
    }

    let mut tool_tint_parity = state.tool_tint_parity;
    insert_transcript_items(
        terminal,
        state,
        items,
        width,
        chunk_rows,
        &mut tool_tint_parity,
    )?;
    state.tool_tint_parity = tool_tint_parity;
    state.transcript.append(items);
    state.transcript = consolidate_progressive_answer_parts(std::mem::take(&mut state.transcript));
    state.canonicalize_completed_answers();
    state.transcript_rendered_width = width;
    Ok(true)
}

fn set_last_tool_expanded(items: &mut [Line_], name: &str, expanded: bool) -> bool {
    if let Some(Line_::Tool {
        expanded: tool_expanded,
        ..
    }) = items
        .iter_mut()
        .rev()
        .find(|item| matches!(item, Line_::Tool { name: tool_name, .. } if tool_name == name))
    {
        *tool_expanded = expanded;
        true
    } else {
        false
    }
}

fn input_border_style(state: &TuiState) -> Style {
    let color = if state.pending_local_auth.is_some() || input_is_login_secret(state) {
        Color::Yellow
    } else {
        match state.approval_profile {
            ApprovalProfile::Always => TRUST_INPUT_BORDER,
            _ => Color::DarkGray,
        }
    };
    Style::default().fg(color)
}

fn input_hint_text(state: &TuiState) -> &'static str {
    if state.pending_local_auth.is_some() {
        "local auth prompt active · Enter submit · Esc cancel"
    } else if input_is_login_secret(state) {
        "login input masked · Enter submits locally · Esc clear/cancel"
    } else if state.pending_perm.is_some() {
        "y once · a always · n deny"
    } else if state.input_display_override.is_some() {
        "paste preview · Enter sends full input"
    } else {
        ""
    }
}

fn transcript_live_indicator_text(state: &TuiState, width: u16) -> Option<Text<'static>> {
    if width == 0
        || !state.agent_busy
        || state.pending_perm.is_some()
        || state.pending_local_auth.is_some()
    {
        return None;
    }
    let status = display_busy_status(derived_busy_status(state));
    let elapsed = live_indicator_elapsed(state).filter(|elapsed| {
        // Keep at least one status cell beside the spinner and elapsed separator.
        width as usize >= 3 + 1 + 5 + text_width(elapsed)
    });
    let spinner_padding = if width < 3 {
        if width == 1 { "" } else { " " }
    } else {
        "  "
    };
    let elapsed_width = elapsed
        .as_deref()
        .map_or(0, |elapsed| 5 + text_width(elapsed));
    let status = clamp_chars(
        &single_line_display_text(&status),
        (width as usize).saturating_sub(3 + elapsed_width),
    );
    let mut top = vec![
        Span::styled(
            SPINNER_FRAMES[(state.frame_count % SPINNER_FRAMES.len() as u64) as usize].to_string(),
            Style::default().fg(Color::Yellow),
        ),
        Span::raw(spinner_padding),
        Span::styled(status, Style::default().fg(Color::DarkGray)),
    ];
    if let Some(elapsed) = elapsed {
        top.push(Span::styled("  ·  ", Style::default().fg(Color::DarkGray)));
        top.push(Span::styled(elapsed, Style::default().fg(Color::Yellow)));
    }
    let status_line = Line::from(top);
    let mut lines = live_indicator_detail(state, width);
    lines.insert(0, status_line);
    Some(Text::from(lines))
}

fn cap_live_indicator_lines(
    mut lines: Vec<Line<'static>>,
    max_rows: usize,
    omission: &'static str,
) -> Vec<Line<'static>> {
    if max_rows == 0 {
        return Vec::new();
    }
    if lines.len() <= max_rows {
        return lines;
    }
    let mut capped = vec![lines.remove(0)];
    if max_rows == 1 {
        return capped;
    }
    if max_rows > 2 {
        capped.push(Line::from(Span::styled(
            omission,
            Style::default().fg(Color::DarkGray),
        )));
    }
    let start = lines.len().saturating_sub(max_rows - capped.len());
    capped.extend(lines.drain(start..));
    capped
}

// The pending approval prompt lives in the viewport, not the transcript:
// inline scrollback is append-only, so a scrollback prompt entry could only be
// updated after the decision by re-emitting the whole history.
fn pending_permission_prompt_text(state: &TuiState, width: u16) -> Option<Text<'static>> {
    let pending = state.pending_perm.as_ref()?;
    if width == 0 {
        return None;
    }
    Some(permission_prompt_text(
        &pending.tool,
        &pending.command,
        pending.risk,
        width,
    ))
}

fn cap_permission_prompt_lines(
    mut lines: Vec<Line<'static>>,
    max_rows: usize,
) -> Vec<Line<'static>> {
    if max_rows == 0 {
        return Vec::new();
    }
    if lines.len() <= max_rows {
        return lines;
    }
    if max_rows == 1 {
        lines.truncate(1);
        return lines;
    }
    // Keep the command head and the trailing key-hint row when clipping.
    let hint = lines.pop();
    lines.truncate(max_rows - 1);
    lines.extend(hint);
    lines
}

fn count_lines_by_width(text: &Text<'_>, width: u16) -> usize {
    text_visual_height(text, width) as usize
}

fn wrapped_tail_source(text: &Text<'static>, width: u16, max_rows: usize) -> Text<'static> {
    let mut lines = Vec::new();
    let mut rows = 0;
    for line in text.lines.iter().rev() {
        let mut line = line.clone();
        let height = Paragraph::new(Text::from(line.clone()))
            .wrap(Wrap { trim: false })
            .line_count(width);
        if height > u16::MAX as usize {
            let mut cells = (max_rows + 2).saturating_mul(width as usize);
            let mut spans = Vec::new();
            for span in line.spans.iter().rev() {
                let mut start = span.content.len();
                for cluster in display_clusters(span.content.as_ref()).into_iter().rev() {
                    if cluster.width > cells {
                        break;
                    }
                    cells -= cluster.width;
                    start = cluster.byte_start;
                }
                if start < span.content.len() {
                    spans.push(Span::styled(span.content[start..].to_string(), span.style));
                }
                if start > 0 {
                    break;
                }
            }
            spans.reverse();
            line.spans = spans;
        }
        rows += Paragraph::new(Text::from(line.clone()))
            .wrap(Wrap { trim: false })
            .line_count(width);
        lines.push(line);
        if rows >= max_rows {
            break;
        }
    }
    lines.reverse();
    Text {
        lines,
        style: text.style,
        alignment: text.alignment,
    }
}

fn collect_wrapped_tail(
    text: &Text<'static>,
    width: u16,
    skip: usize,
    max_rows: usize,
) -> Vec<Line<'static>> {
    if width == 0 || max_rows == 0 {
        return Vec::new();
    }
    let total = Paragraph::new(borrowed_text_lines(text, 0, text.lines.len()))
        .wrap(Wrap { trim: false })
        .line_count(width);
    let start = skip.max(total.saturating_sub(max_rows));
    let max_rows = total.saturating_sub(start).min(max_rows);
    if start > u16::MAX as usize && max_rows > 0 {
        let suffix = wrapped_tail_source(text, width, max_rows);
        let suffix_total = Paragraph::new(borrowed_text_lines(&suffix, 0, suffix.lines.len()))
            .wrap(Wrap { trim: false })
            .line_count(width);
        let mut rows = collect_wrapped_tail(&suffix, width, 0, max_rows);
        if suffix_total > max_rows {
            rows.remove(0);
        }
        if start > skip {
            rows.insert(
                0,
                Line::from(Span::styled("…", Style::default().fg(Color::DarkGray))),
            );
        }
        return rows;
    }
    let height = max_rows as u16;
    if height == 0 {
        return Vec::new();
    }
    let area = Rect::new(0, 0, width, height);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    Widget::render(
        Paragraph::new(text.clone())
            .wrap(Wrap { trim: false })
            .scroll((start.min(u16::MAX as usize) as u16, 0)),
        area,
        &mut buffer,
    );
    let mut rows = buffer_to_lines(&buffer, area);
    if start > skip {
        rows.insert(
            0,
            Line::from(Span::styled("…", Style::default().fg(Color::DarkGray))),
        );
    }
    rows
}

fn collect_wrapped_lines(text: &Text<'static>, width: u16) -> Vec<Line<'static>> {
    if width == 0 {
        return Vec::new();
    }
    let height = count_lines_by_width(text, width)
        .max(1)
        .min(u16::MAX as usize) as u16;
    let paragraph = Paragraph::new(text.clone()).wrap(Wrap { trim: false });
    let area = Rect::new(0, 0, width, height);
    let mut buffer = ratatui::buffer::Buffer::empty(area);
    Widget::render(paragraph, area, &mut buffer);
    buffer_to_lines(&buffer, area)
}

fn render_transcript(frame: &mut ratatui::Frame, state: &mut TuiState, transcript_area: Rect) {
    let content_area = transcript_content_rect(transcript_area);
    let content_width = transcript_render_width(content_area.width);
    let pending_prompt = pending_permission_prompt_text(state, content_width);
    let prompt_active = pending_prompt.is_some();
    let live_text = pending_prompt.or_else(|| transcript_live_indicator_text(state, content_width));
    let available_rows = if slash_popup_visible(state) {
        slash_popup_layout(
            frame.area(),
            state.input_area,
            &slash_completions(&state.input),
        )
        .map_or(transcript_area.height, |layout| {
            layout
                .rect
                .y
                .saturating_sub(transcript_area.y)
                .min(transcript_area.height)
        })
    } else {
        transcript_area.height
    } as usize;
    let mut live_lines = live_text
        .as_ref()
        .map(|text| {
            let lines = collect_wrapped_lines(text, content_width);
            if prompt_active {
                cap_permission_prompt_lines(lines, transcript_area.height as usize)
            } else {
                let (detail_rows, omission) = if state.active_answer.is_some() {
                    (8, "│ …")
                } else {
                    (THINKING_DETAIL_MAX_ROWS, "  …")
                };
                cap_live_indicator_lines(lines, available_rows.min(detail_rows + 1), omission)
            }
        })
        .unwrap_or_default();
    if !live_lines.is_empty()
        && available_rows > live_lines.len()
        && state.last_line_needs_history_spacing()
        && !state
            .active_answer
            .as_ref()
            .is_some_and(|answer| answer.started)
    {
        live_lines.insert(0, Line::from(""));
    }
    let live_indicator_lines = live_lines.len();

    if transcript_area.width == 0 || transcript_area.height == 0 || live_indicator_lines == 0 {
        state.set_transcript_layout(TranscriptLayoutState {
            transcript_area: content_area,
            input_area: state.input_area,
            live_indicator_lines: 0,
            live_indicator_top_padding: 0,
            live_indicator_visible: false,
            live_indicator_scroll_start: 0,
            live_indicator_scroll_end: 0,
            transcript_line_layout: Vec::new(),
            live_indicator_line_layout: None,
            live_indicator_text: live_text,
        });
        return;
    }

    let live_height = live_indicator_lines.min(available_rows) as u16;
    let live_start = available_rows.saturating_sub(live_height as usize);
    let live_area = Rect::new(
        content_area.x,
        content_area.y.saturating_add(live_start as u16),
        content_area.width,
        live_height,
    );
    let first_visible = live_lines.len().saturating_sub(live_height as usize);
    let text = Text::from(live_lines[first_visible..].to_vec());
    render_widget_safe(
        frame,
        Paragraph::new(text).wrap(Wrap { trim: false }),
        live_area,
    );

    state.set_transcript_layout(TranscriptLayoutState {
        transcript_area: content_area,
        input_area: state.input_area,
        live_indicator_lines,
        live_indicator_top_padding: live_start,
        live_indicator_visible: true,
        live_indicator_scroll_start: live_start,
        live_indicator_scroll_end: live_start.saturating_add(live_indicator_lines),
        transcript_line_layout: Vec::new(),
        live_indicator_line_layout: Some((
            live_start,
            live_start.saturating_add(live_indicator_lines),
        )),
        live_indicator_text: live_text,
    });
}

fn queue_permission_request(
    state: &mut TuiState,
    name: String,
    input: Value,
    responder: std::sync::mpsc::SyncSender<Choice>,
) {
    let risk = crate::tool_policy::classify_command_risk(&name, &input);
    let tier = PermissionTier::from_risk(risk);
    let command = permission_command_text(&name, &input);
    let audit_label = permission_audit_label(&name, &input);
    state.show_help = false;
    state.show_todos = false;
    state.close_resume_picker();
    state.path_picker = None;
    state.status = "thinking".to_string();
    if let Some(previous) = state.pending_perm.take() {
        state.queue(Line_::PermissionResult {
            command: previous.audit_label,
            approved: false,
            always: false,
        });
        let _ = previous.responder.try_send(Choice::Deny);
    }
    // The pending prompt renders inside the viewport, never into scrollback:
    // inline scrollback is append-only, so updating a flushed prompt entry
    // after the decision would force a duplicate full-history re-emit.
    state.pending_perm = Some(PendingPermission {
        tool: name,
        audit_label,
        command,
        risk,
        tier,
        responder,
    });
}

fn queue_local_auth_secret_request(
    state: &mut TuiState,
    tool: String,
    message: String,
    responder: impl Into<LocalAuthResponder>,
) {
    let previous = state.pending_local_auth.take();
    clear_secret_string(&mut state.local_auth_input);
    state.show_help = false;
    state.show_todos = false;
    state.close_resume_picker();
    state.path_picker = None;
    if let Some(pending) = previous {
        let _ = pending.responder.send(LocalAuthSecret::Canceled);
    }
    state.status = format!("local auth for {tool}");
    state.push_debug_event(format!("local auth secret prompt · {tool}"));
    state.pending_local_auth = Some(PendingLocalAuth {
        tool,
        message,
        responder: responder.into(),
        request: None,
    });
}

const RESUME_PAGE_CANDIDATES: usize = 64;

struct ResumeDiscovery {
    candidates: std::vec::IntoIter<(String, PathBuf)>,
    seat: Option<String>,
    project_key: Option<String>,
}

impl ResumeDiscovery {
    fn start(
        root: &Path,
        seat: Option<String>,
        cancelled: &std::sync::atomic::AtomicBool,
    ) -> Result<Self, String> {
        use crate::session::{consider_latest_session, latest_sessions_dir, session_file_modified};
        if cancelled.load(Ordering::Relaxed) {
            return Err("session lookup cancelled".into());
        }
        let dir = latest_sessions_dir(root);
        let leaf = format!("{}.jsonl", crate::LATEST_SESSION_NAME);
        let mut autosaved = Vec::new();
        let mut named = Vec::new();
        let legacy = dir.join(&leaf);
        let mut latest = None;
        if seat.is_none() {
            consider_latest_session(
                &mut latest,
                &legacy,
                session_file_modified(&legacy).flatten(),
            );
        }
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("reading {}: {error}", dir.display())),
        };
        for entry in entries.into_iter().flatten().flatten() {
            if cancelled.load(Ordering::Relaxed) {
                return Err("session lookup cancelled".into());
            }
            let path = entry.path();
            // Known ordinary files cannot contain an autosave. Follow symlinked
            // directories as before, and keep the probe if file_type is unavailable.
            if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
                let autosave = path.join(&leaf);
                if let Some(modified) = session_file_modified(&autosave) {
                    if seat.is_none() {
                        consider_latest_session(&mut latest, &autosave, modified);
                    }
                    autosaved.push((modified, entry.file_name(), autosave));
                }
            }
            if path.extension().is_some_and(|ext| ext == "jsonl")
                && let Some(name) = path.file_stem().and_then(|stem| stem.to_str())
                && name != crate::LATEST_SESSION_NAME
            {
                named.push((name.to_string(), path));
            }
        }
        if cancelled.load(Ordering::Relaxed) {
            return Err("session lookup cancelled".into());
        }
        named.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        autosaved.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let latest = if let Some(id) = seat.as_deref() {
            crate::seats::latest_session_path(root, id).ok()
        } else if let Some((_, path)) = latest {
            Some(path)
        } else {
            legacy.is_file().then_some(legacy)
        };
        let mut candidates = Vec::with_capacity(1 + autosaved.len() + named.len());
        if let Some(path) = &latest {
            candidates.push(("Latest".to_string(), path.clone()));
        }
        // Keep named sessions within reach even when the autosave archive is large.
        candidates.extend(
            named
                .into_iter()
                .filter(|(_, path)| Some(path) != latest.as_ref())
                .map(|(name, path)| (format!("Named · {name}"), path)),
        );
        candidates.extend(
            autosaved
                .into_iter()
                .filter(|(_, _, path)| Some(path) != latest.as_ref())
                .map(|(_, name, path)| (format!("Autosaved · {}", name.to_string_lossy()), path)),
        );
        let project_key = seat.as_ref().map(|_| crate::session::project_key(root));
        Ok(Self {
            candidates: candidates.into_iter(),
            seat,
            project_key,
        })
    }

    fn next_page(mut self, cancelled: &std::sync::atomic::AtomicBool) -> ResumePage {
        let mut projects = HashMap::new();
        let mut choices = Vec::new();
        for (label, path) in self.candidates.by_ref().take(RESUME_PAGE_CANDIDATES) {
            if cancelled.load(Ordering::Relaxed) {
                break;
            }
            let header = (|| {
                let mut reader = io::BufReader::new(crate::session::open_session_file(&path).ok()?);
                let line = crate::session::read_session_header_line(&mut reader, &path).ok()?;
                crate::session::parse_session_header(line.trim_end()).ok()
            })();
            let Some(header) = header else { continue };
            if let Some(expected) = self.seat.as_deref() {
                if header.seat.as_ref().is_some_and(|seat| seat.id != expected) {
                    continue;
                }
                if let Some(saved_root) = header.sandbox.as_deref() {
                    let Ok(saved_root) = std::fs::canonicalize(saved_root) else {
                        continue;
                    };
                    let key = projects
                        .entry(saved_root)
                        .or_insert_with_key(|root| crate::session::project_key(root));
                    if self.project_key.as_ref() != Some(key) {
                        continue;
                    }
                } else if header.seat.is_some() {
                    continue;
                }
            }
            let started = crate::session_started_at_utc(header.session_id.as_deref(), &path)
                .unwrap_or_else(|| "unknown".to_string());
            choices.push(ResumeChoice {
                label,
                started,
                path,
            });
        }
        ResumePage {
            choices,
            remaining: (self.candidates.len() != 0).then_some(self),
        }
    }
}

fn render_path_picker(frame: &mut ratatui::Frame, state: &mut TuiState, area: Rect) {
    let Some(picker) = state.path_picker.as_mut() else {
        return;
    };
    let rect = centered_rect(area, 80, area.height.min(12));
    if rect.width < 12 || rect.height < 5 {
        return;
    }
    let visible = rect.height.saturating_sub(4) as usize;
    let selected = picker.selected.min(picker.matches.len().saturating_sub(1));
    picker.selected = selected;
    if selected < picker.scroll {
        picker.scroll = selected;
    } else if selected >= picker.scroll + visible {
        picker.scroll = selected + 1 - visible;
    }
    let progress = if picker.loading {
        " · scanning…".to_string()
    } else {
        format!(
            " · {}/{}{}",
            picker.matches.len(),
            picker.match_count,
            if picker.truncated {
                " · scan limited"
            } else {
                ""
            }
        )
    };
    let query = clamp_chars(
        &sanitize_display_text(&picker.query),
        (rect.width as usize).saturating_sub(8 + text_width(&progress)),
    );
    let mut lines = vec![Line::from(format!(" find: {query}{progress}"))];
    lines.push(Line::from(format!(
        " in: {}",
        truncate_path_for_cells(
            &single_line_display_text(
                &path_query_label(
                    picker
                        .directory
                        .strip_prefix(&picker.root)
                        .ok()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or(Path::new(".")),
                )
                .unwrap_or_else(|| picker.directory.to_string_lossy()),
            ),
            rect.width.saturating_sub(7) as usize,
        )
    )));
    if picker.matches.is_empty() && !picker.loading {
        lines.push(Line::from(" no matches · Left to go up"));
    }
    for (row, &index) in picker
        .matches
        .iter()
        .enumerate()
        .skip(picker.scroll)
        .take(visible)
    {
        let choice = &picker.choices[index];
        let relative = choice
            .path
            .strip_prefix(&picker.directory)
            .unwrap_or(&choice.path);
        let label = path_query_label(relative).unwrap_or_else(|| relative.to_string_lossy());
        let label = sanitize_display_text(&label);
        let label = truncate_path_for_cells(&label, rect.width.saturating_sub(6) as usize);
        let text = format!(
            " {} {}{}",
            if row == selected { '▸' } else { ' ' },
            label,
            if choice.directory { "/" } else { "" }
        );
        let style = if row == selected {
            Style::default().fg(Color::Black).bg(Color::Cyan)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(text, style)));
    }
    let footer = format!(
        " Enter insert · → browse · ← parent · Esc cancel{} ",
        if picker.truncated {
            " · scan limited"
        } else {
            ""
        }
    );
    let widget = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" project paths ")
            .title_bottom(Span::styled(
                clamp_chars(&footer, rect.width.saturating_sub(2) as usize),
                Style::default().fg(Color::DarkGray),
            ))
            .border_style(Style::default().fg(Color::Cyan)),
    );
    render_widget_safe(frame, Clear, rect);
    render_widget_safe(frame, widget, rect);
}

fn render_resume_picker(frame: &mut ratatui::Frame, state: &mut TuiState, area: Rect) {
    let Some(picker) = state.resume_picker.as_mut() else {
        return;
    };
    let count = picker.row_count(state.resume_request.is_some());
    if count == 0 {
        return;
    }
    let rect = centered_rect(area, 76, area.height.min(10));
    let visible = rect.height.saturating_sub(2) as usize;
    if visible == 0 {
        return;
    }
    let selected = picker.selected.min(count - 1);
    picker.selected = selected;
    if selected < picker.scroll {
        picker.scroll = selected;
    } else if selected >= picker.scroll.saturating_add(visible) {
        picker.scroll = selected + 1 - visible;
    }
    picker.scroll = picker.scroll.min(count.saturating_sub(visible));
    let width = rect.width.saturating_sub(4) as usize;
    let mut rows = Vec::new();
    for (index, choice) in picker
        .choices
        .iter()
        .enumerate()
        .skip(picker.scroll)
        .take(visible)
    {
        let label = single_line_display_text(&choice.label);
        let started = single_line_display_text(&choice.started);
        let path = single_line_display_text(&choice.path.to_string_lossy());
        let started = clamp_chars(&started, width);
        let started_width = text_width(&started);
        let label_budget = width
            .saturating_sub(started_width)
            .saturating_sub(3)
            .min(width / 3);
        let label = clamp_chars(&label, label_budget);
        let mut text = if label.is_empty() {
            started
        } else {
            format!("{label} · {started}")
        };
        let path_budget = width.saturating_sub(text_width(&text)).saturating_sub(3);
        let path = truncate_path_for_cells(&path, path_budget);
        if !path.is_empty() {
            text.push_str(" · ");
            text.push_str(&path);
        }
        let style = if index == selected {
            Style::default().fg(Color::Black).bg(Color::Cyan)
        } else {
            Style::default()
        };
        rows.push(Line::from(Span::styled(
            format!("{} {text}", if index == selected { '▸' } else { ' ' }),
            style,
        )));
    }
    if count > picker.choices.len() && rows.len() < visible {
        let text = if state.resume_request.is_some() {
            "Loading more sessions…"
        } else {
            "Load more sessions…"
        };
        let text = clamp_chars(text, width);
        let style = if selected == picker.choices.len() {
            Style::default().fg(Color::Black).bg(Color::Cyan)
        } else {
            Style::default().fg(Color::Cyan)
        };
        rows.push(Line::from(Span::styled(
            format!(
                "{} {text}",
                if selected == picker.choices.len() {
                    '▸'
                } else {
                    ' '
                }
            ),
            style,
        )));
    }
    let footer = format!(
        " {}/{count} · Enter select · Esc cancel · ↑↓/Pg scroll ",
        selected + 1
    );
    let widget = Paragraph::new(rows).block(
        Block::default()
            .borders(Borders::ALL)
            .title(" resume session ")
            .title_bottom(Span::styled(
                clamp_chars(&footer, rect.width.saturating_sub(2) as usize),
                Style::default().fg(Color::DarkGray),
            ))
            .border_style(Style::default().fg(Color::Cyan)),
    );
    render_widget_safe(frame, Clear, rect);
    render_widget_safe(frame, widget, rect);
}

fn help_overlay_text(width: u16) -> Text<'static> {
    let keymap_rows: &[(&str, &str)] = &[
        ("Enter", "submit prompt"),
        ("Shift+Enter / Alt+Enter", "insert newline"),
        ("Ctrl+B", "open backend output viewer while bash runs"),
        ("Ctrl+L", "show the current todo list (read-only)"),
        ("Ctrl+P", "find a project path and insert it into the draft"),
        ("Ctrl+O", "toggle last tool output"),
        ("Ctrl+T", "toggle token/status details"),
        ("Paste", "multi-line paste is inserted without auto-submit"),
        ("Esc", "clear input / close this help"),
        ("Ctrl+C", "interrupt agent (twice = quit)"),
        (
            "Auth secrets",
            "never type sudo passwords here; use local auth prompts",
        ),
        ("Ctrl+D", "quit"),
        ("Ctrl+V", "toggle thinking detail"),
        ("Ctrl+I", "toggle inspector/debug pane"),
        (
            "Tab / Shift+Tab",
            "cycle reasoning depth (slash completion when typing /)",
        ),
        ("Ctrl+E", "cycle reasoning depth"),
        ("PgUp / PgDn", "scroll transcript"),
        (
            "Up / Down",
            "move through draft lines; browse history on one line",
        ),
        ("Home / End", "start or end of current line"),
        (
            "Ctrl+A / U / K / W",
            "line start / delete left / delete right / delete word",
        ),
        ("? / F1", "toggle this help (F1 works with a draft)"),
    ];
    let legend_rows: &[(&str, &str)] = &[
        ("input/new/cache/out", "exact token counters in details"),
        ("Ctx [████░░░░░░]", "last request context window usage"),
        ("Ctrl+T", "show exact token counters"),
        ("● / ⠋", "ready / busy spinner"),
        (
            "Branch(master (dirty))",
            "git branch and working tree state",
        ),
    ];
    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(Span::styled(
        "keymap",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));
    for (key, desc) in keymap_rows {
        if width < 50 {
            lines.push(Line::from(Span::styled(
                format!("  {key}"),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )));
            lines.extend(
                wrap_plain_words_visual(desc, width.saturating_sub(4).max(1) as usize)
                    .into_iter()
                    .map(|row| Line::from(format!("    {row}"))),
            );
        } else {
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {key:<26}"),
                    Style::default()
                        .fg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled((*desc).to_string(), Style::default()),
            ]));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "status line",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    lines.push(Line::from(""));
    for (sym, desc) in legend_rows {
        if width < 50 {
            lines.push(Line::from(Span::styled(
                format!("  {sym}"),
                Style::default().fg(Color::Green),
            )));
            lines.extend(
                wrap_plain_words_visual(desc, width.saturating_sub(4).max(1) as usize)
                    .into_iter()
                    .map(|row| Line::from(format!("    {row}"))),
            );
        } else {
            lines.push(Line::from(vec![
                Span::styled(format!("  {sym:<20}"), Style::default().fg(Color::Green)),
                Span::styled((*desc).to_string(), Style::default()),
            ]));
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "  ?/Esc close · ↑↓/Pg scroll",
        Style::default().fg(Color::DarkGray),
    )));
    Text::from(lines)
}

fn help_overlay_layout(area: Rect, help: &Text<'_>) -> (Rect, usize, usize) {
    let rect = centered_rect(area, 72, area.height);
    let visible = rect.height.saturating_sub(2) as usize;
    let total = if visible == 0 {
        0
    } else {
        count_lines_by_width(help, rect.width.saturating_sub(2).max(1))
    };
    (rect, visible, total)
}

fn render_help_overlay(frame: &mut ratatui::Frame, state: &mut TuiState, area: Rect) {
    let help = help_overlay_text(area.width.min(72).saturating_sub(2));
    let (rect, visible, total) = help_overlay_layout(area, &help);
    state.help_scroll = state.help_scroll.min(total.saturating_sub(visible));
    let position = if total > visible {
        format!(
            " ↑↓/Pg scroll · {}/{} · Esc close ",
            state.help_scroll + 1,
            total.saturating_sub(visible) + 1
        )
    } else {
        " Esc/? close ".to_string()
    };
    let widget = Paragraph::new(help)
        .wrap(Wrap { trim: false })
        .scroll((state.help_scroll.min(u16::MAX as usize) as u16, 0))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(
                    " help ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ))
                .title_bottom(Span::styled(
                    clamp_chars(&position, rect.width.saturating_sub(2) as usize),
                    Style::default().fg(Color::DarkGray),
                ))
                .border_style(Style::default().fg(Color::Cyan)),
        );
    render_widget_safe(frame, Clear, rect);
    render_widget_safe(frame, widget, rect);
}

fn centered_rect(area: ratatui::layout::Rect, width: u16, height: u16) -> ratatui::layout::Rect {
    let w = width.min(area.width);
    let h = height.min(area.height);
    let x = area.x + (area.width.saturating_sub(w)) / 2;
    let y = area.y + (area.height.saturating_sub(h)) / 2;
    ratatui::layout::Rect::new(x, y, w, h)
}

fn clip_rect(
    rect: ratatui::layout::Rect,
    bounds: ratatui::layout::Rect,
) -> Option<ratatui::layout::Rect> {
    let left = rect.left().max(bounds.left());
    let top = rect.top().max(bounds.top());
    let right = rect.right().min(bounds.right());
    let bottom = rect.bottom().min(bounds.bottom());
    if right <= left || bottom <= top {
        return None;
    }
    Some(ratatui::layout::Rect::new(
        left,
        top,
        right.saturating_sub(left),
        bottom.saturating_sub(top),
    ))
}

fn empty_rect(origin: ratatui::layout::Rect) -> ratatui::layout::Rect {
    ratatui::layout::Rect::new(origin.x, origin.y, 0, 0)
}

fn render_widget_safe<W: Widget>(
    frame: &mut ratatui::Frame,
    widget: W,
    rect: ratatui::layout::Rect,
) {
    if let Some(rect) = clip_rect(rect, frame.area()) {
        frame.render_widget(widget, rect);
    }
}

struct SlashPopupLayout {
    rect: ratatui::layout::Rect,
    visible_count: usize,
    name_width: usize,
}

#[derive(Clone, Copy, Debug)]
struct TuiLayout {
    transcript_area: ratatui::layout::Rect,
    input_area: ratatui::layout::Rect,
    status_area: ratatui::layout::Rect,
    inspector_area: ratatui::layout::Rect,
}

fn inspector_width(area_width: u16) -> u16 {
    if area_width < 120 {
        0
    } else {
        (area_width / 3).clamp(34, 56)
    }
}

fn compute_layout(area: ratatui::layout::Rect, state: &TuiState) -> TuiLayout {
    let status_height = if state.show_status_details { 2 } else { 1 }.min(area.height);
    let input_height = input_panel_height(state, area.height, area.width);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(input_height),
            Constraint::Length(status_height),
        ])
        .split(area);

    let main_area = chunks[0];
    let inspector_width = if state.show_inspector {
        inspector_width(area.width).min(main_area.width.saturating_sub(40))
    } else {
        0
    };
    let (transcript_rect, inspector_rect) = if inspector_width > 0 {
        let horizontal = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(40), Constraint::Length(inspector_width)])
            .split(main_area);
        (horizontal[0], horizontal[1])
    } else {
        (main_area, empty_rect(main_area))
    };

    TuiLayout {
        transcript_area: clip_rect(transcript_rect, area).unwrap_or_else(|| empty_rect(area)),
        input_area: clip_rect(chunks[1], area).unwrap_or_else(|| empty_rect(area)),
        status_area: clip_rect(chunks[2], area).unwrap_or_else(|| empty_rect(area)),
        inspector_area: clip_rect(inspector_rect, area).unwrap_or_else(|| empty_rect(area)),
    }
}

fn slash_popup_visible(state: &TuiState) -> bool {
    !state.show_help
        && !state.show_todos
        && state.resume_picker.is_none()
        && state.path_picker.is_none()
        && state.resume_request.is_none()
        && !state.resume_loading
        && state.pending_local_auth.is_none()
        && state.pending_perm.is_none()
        && !state.show_inspector
        && (!state.agent_busy || state.input.starts_with('/'))
}

fn slash_popup_layout(
    area: ratatui::layout::Rect,
    input_area: ratatui::layout::Rect,
    completions: &[SlashCompletion],
) -> Option<SlashPopupLayout> {
    let available_height = input_area.y.saturating_sub(area.y).min(area.height);
    if completions.is_empty() || area.width < 3 || available_height < 3 {
        return None;
    }

    let visible_count = completions
        .len()
        .min(SLASH_COMPLETION_MAX_VISIBLE)
        .min(available_height.saturating_sub(2) as usize);
    if visible_count == 0 {
        return None;
    }

    let name_width = completions
        .iter()
        .take(visible_count)
        .map(|c| text_width(c.text.as_str()))
        .max()
        .unwrap_or(0);

    let area_right = area.x.saturating_add(area.width);
    let popup_x = input_area
        .x
        .saturating_add(1)
        .min(area_right.saturating_sub(1));
    let max_popup_w = area_right.saturating_sub(popup_x);
    if max_popup_w < 3 {
        return None;
    }

    let desired_w = (name_width as u16).saturating_add(28).max(30);
    let popup_w = desired_w.min(max_popup_w);
    let popup_h = (visible_count as u16).saturating_add(2);
    let popup_y = area
        .y
        .saturating_add(available_height)
        .saturating_sub(popup_h);

    Some(SlashPopupLayout {
        rect: ratatui::layout::Rect::new(popup_x, popup_y, popup_w, popup_h),
        visible_count,
        name_width,
    })
}

fn inspector_lines(state: &TuiState, width: u16, height: u16) -> Text<'static> {
    let inner = width.saturating_sub(2).max(1) as usize;
    let mut lines = Vec::new();
    let status = display_busy_status(derived_busy_status(state));
    lines.push(Line::from(vec![
        Span::styled("Status ", Style::default().fg(Color::DarkGray)),
        Span::styled(status, Style::default().fg(Color::Yellow)),
    ]));
    lines.push(Line::from(vec![
        Span::styled("Model  ", Style::default().fg(Color::DarkGray)),
        Span::styled(
            clamp_chars(&state.model, inner.saturating_sub(7)),
            Style::default().fg(Color::Cyan),
        ),
    ]));
    if let Some((ctx_used, window, pct, color)) = context_usage(state) {
        lines.push(Line::from(vec![
            Span::styled("Context ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!(
                    "{} / {} ({pct}%)",
                    format_count(ctx_used),
                    format_count(window)
                ),
                Style::default().fg(color),
            ),
        ]));
    }
    if let Some((total, summary)) = turn_tool_summary(&state.turn_tool_counts) {
        lines.push(Line::from(vec![
            Span::styled("Tools  ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                clamp_chars(&format!("{total}: {summary}"), inner.saturating_sub(7)),
                Style::default().fg(Color::Green),
            ),
        ]));
    }
    if state.turn_error_count > 0 {
        lines.push(Line::from(vec![
            Span::styled("Errors ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                state.turn_error_count.to_string(),
                Style::default().fg(Color::Red),
            ),
        ]));
    }
    if state.thinking_reconcile_mismatches > 0 {
        lines.push(Line::from(vec![
            Span::styled("Thinking mismatches ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                state.thinking_reconcile_mismatches.to_string(),
                Style::default().fg(Color::Yellow),
            ),
        ]));
    }
    if let Some(active) = &state.active_thinking {
        let open = active.open_units();
        if !active.units.is_empty() || !open.is_empty() {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                "Thinking",
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            )));
            let mut thinking_rows = Vec::new();
            for unit in active.units.iter().chain(open.iter()).rev() {
                let rows = render_thinking_unit(
                    &unit.text,
                    unit.section_start,
                    inner.min(u16::MAX as usize) as u16,
                );
                let remaining = THINKING_DETAIL_MAX_ROWS.saturating_sub(thinking_rows.len());
                thinking_rows.extend(rows.into_iter().rev().take(remaining));
                if thinking_rows.len() == THINKING_DETAIL_MAX_ROWS {
                    break;
                }
            }
            thinking_rows.reverse();
            lines.extend(thinking_rows);
        }
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Debug events",
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    )));
    let reserved = lines.len().saturating_add(2);
    let event_take = (height as usize).saturating_sub(reserved).max(1);
    for event in state
        .debug_events
        .iter()
        .rev()
        .take(event_take)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
    {
        let event = sanitize_display_text(event);
        for (idx, row) in wrap_plain_words_visual(&event, inner.saturating_sub(2).max(1))
            .into_iter()
            .enumerate()
        {
            let prefix = if idx == 0 { "• " } else { "  " };
            lines.push(Line::from(vec![
                Span::styled(prefix.to_string(), Style::default().fg(Color::DarkGray)),
                Span::styled(row, Style::default().fg(Color::DarkGray)),
            ]));
            if lines.len() >= height.saturating_sub(1) as usize {
                break;
            }
        }
        if lines.len() >= height.saturating_sub(1) as usize {
            break;
        }
    }
    lines.push(Line::from(Span::styled(
        "Ctrl+I hide",
        Style::default().fg(Color::DarkGray),
    )));
    Text::from(lines)
}

fn local_auth_overlay_text(state: &TuiState) -> Text<'static> {
    let Some(pending) = state.pending_local_auth.as_ref() else {
        return Text::from("");
    };
    let bullets = "•".repeat(state.local_auth_input.chars().count().min(32));
    let shown = if bullets.is_empty() {
        "<hidden>".to_string()
    } else {
        bullets
    };
    let (header, input_label) = match pending.tool.as_str() {
        "git" => ("git credential for ".to_string(), "Token/password: "),
        _ => ("sudo password for ".to_string(), "Password: "),
    };
    Text::from(vec![
        Line::from(vec![
            Span::styled(header, Style::default().fg(Color::Yellow)),
            Span::styled(
                pending.tool.clone(),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(Span::styled(
            pending.message.clone(),
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(vec![
            Span::styled(input_label, Style::default().fg(Color::Yellow)),
            Span::styled(shown, Style::default().fg(Color::Yellow)),
        ]),
        Line::from(Span::styled(
            "Paste token/password here · Enter submit · Esc cancel · kept local",
            Style::default().fg(Color::DarkGray),
        )),
    ])
}

fn render_local_auth_overlay(frame: &mut ratatui::Frame, state: &TuiState, area: Rect) {
    if state.pending_local_auth.is_none() {
        return;
    }
    let text = local_auth_overlay_text(state);
    let width = area.width.clamp(20, 72);
    let height = (text.lines.len() as u16)
        .saturating_add(2)
        .min(area.height.max(1));
    let rect = centered_rect(area, width, height);
    let widget = Paragraph::new(text).wrap(Wrap { trim: false }).block(
        Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(
                " local auth ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))
            .border_style(Style::default().fg(Color::Yellow)),
    );
    render_widget_safe(frame, Clear, rect);
    render_widget_safe(frame, widget, rect);
}

fn apply_tui_shutdown_message(state: &mut TuiState, msg: ToTui) {
    match msg {
        ToTui::Event(event) | ToTui::LiveDelta { event, .. } => state.apply_event(event),
        ToTui::PermissionRequest { responder, .. } => {
            let _ = responder.try_send(Choice::Deny);
        }
        _ => {}
    }
}

fn apply_tui_message(state: &mut TuiState, msg: ToTui) {
    match msg {
        ToTui::LiveDelta { event, .. } => state.apply_event(event),
        ToTui::Event(ev) => state.apply_event(ev),
        ToTui::PermissionRequest {
            name,
            input,
            responder,
        } => {
            state.close_backend_viewer();
            queue_permission_request(state, name, input, responder);
        }
        ToTui::LocalAuthSecretRequest {
            tool,
            message,
            responder,
        } => {
            state.close_backend_viewer();
            queue_local_auth_secret_request(state, tool, message, responder);
        }
        ToTui::AsyncLocalAuthSecretRequest {
            tool,
            message,
            responder,
            request,
        } => {
            if !responder.is_closed() {
                state.close_backend_viewer();
                queue_local_auth_secret_request(
                    state,
                    tool,
                    message,
                    LocalAuthResponder::Async(responder),
                );
                if let Some(pending) = &mut state.pending_local_auth {
                    pending.request = Some(request);
                }
            }
        }
        ToTui::CancelLocalAuth(request) => {
            if state
                .pending_local_auth
                .as_ref()
                .and_then(|pending| pending.request.as_ref())
                .is_some_and(|active| Arc::ptr_eq(active, &request))
            {
                cancel_local_auth_secret(state);
            }
        }
        ToTui::GitSummary {
            root,
            epoch,
            summary,
        } => {
            if root == state.sandbox_path && epoch == state.git_epoch {
                state.apply_git_branch_refresh(summary);
            }
        }
        ToTui::ResumeLoaded { root, git, todos } => {
            state.background_compaction = None;
            state.resume_loading = false;
            state.git_epoch = state.git_epoch.wrapping_add(1);
            state.sandbox = root.display().to_string();
            state.sandbox_path = root;
            state.path_picker = None;
            state.apply_git_branch_refresh(git);
            state.set_todo_items(todos);
        }
        ToTui::RootChanged(root) => {
            state.background_compaction = None;
            if state.resume_request.is_some() || state.resume_picker.is_some() {
                state.close_resume_picker();
                state.status = "ready".to_string();
            }
            state.sandbox = root.display().to_string();
            state.sandbox_path = root;
            state.path_picker = None;
            state.git_epoch = state.git_epoch.wrapping_add(1);
            state.git_branch_refreshed = None;
            state.git_refresh_in_flight = false;
            state.git_branch = None;
        }
        ToTui::PathChoices {
            request_id,
            root,
            directory,
            choices,
            truncated,
        } => {
            if let Some(picker) = state.path_picker.as_mut()
                && picker.request_id == request_id
                && picker.root == root
                && picker.directory == directory
                && state.sandbox_path == root
            {
                picker.choices = choices;
                picker.truncated = truncated;
                picker.loading = false;
                picker.filter();
            }
        }
        ToTui::ResumeLoadFailed(error) => {
            state.resume_loading = false;
            state.apply_event(AgentEvent::Error(format!("[resume error] {error}")));
            state.status = "ready".to_string();
        }
        ToTui::ResumeChoices { request_id, result } => {
            if state.resume_request.is_some() && state.resume_request_id == request_id {
                state.resume_request = None;
                match result {
                    Ok(page) => {
                        let picker = state.resume_picker.get_or_insert_with(|| ResumePicker {
                            choices: Vec::new(),
                            selected: 0,
                            scroll: 0,
                            remaining: None,
                        });
                        picker.choices.extend(page.choices);
                        picker.remaining = page.remaining;
                        let count = picker.row_count(false);
                        if count == 0 {
                            state.resume_picker = None;
                            state.queue(Line_::Info(
                                "no saved sessions; /resume NAME or PATH still works".to_string(),
                            ));
                            state.status = "ready".to_string();
                        } else {
                            picker.selected = picker.selected.min(count - 1);
                            state.status = "choose session to resume".to_string();
                        }
                    }
                    Err(error) => {
                        state.resume_picker = None;
                        state.queue(Line_::Error(format!("session picker unavailable: {error}")));
                        state.status = "ready".to_string();
                    }
                }
            }
        }
    }
}

#[derive(Default)]
struct StreamBurst {
    events: Vec<AgentEvent>,
    bytes: usize,
    deadline: Option<tokio::time::Instant>,
}

impl StreamBurst {
    // True means the caller should render. Only the three delta variants can
    // defer rendering; every other UI message is an immediate boundary.
    fn receive(&mut self, state: &mut TuiState, msg: ToTui, now: tokio::time::Instant) -> bool {
        let event = match msg {
            ToTui::Event(
                event @ (AgentEvent::TextDelta(_)
                | AgentEvent::ThinkingDelta(_)
                | AgentEvent::ToolOutputDelta { .. }),
            )
            | ToTui::LiveDelta { event, .. } => event,
            other => {
                self.flush(state);
                apply_tui_message(state, other);
                return true;
            }
        };
        let size = match &event {
            AgentEvent::TextDelta(text)
            | AgentEvent::ThinkingDelta(text)
            | AgentEvent::ToolOutputDelta { text, .. } => text.len(),
            _ => {
                self.flush(state);
                state.apply_event(event);
                return true;
            }
        };
        self.bytes = self.bytes.saturating_add(size);
        self.events.push(event);
        let deadline = *self.deadline.get_or_insert(now + STREAM_BURST_INTERVAL);
        if now >= deadline
            || self.events.len() >= STREAM_BURST_EVENT_CAP
            || self.bytes >= STREAM_BURST_BYTE_CAP
        {
            self.flush(state);
            return true;
        }
        false
    }

    fn flush(&mut self, state: &mut TuiState) {
        for event in self.events.drain(..) {
            state.apply_event(event);
        }
        self.deadline = None;
        self.bytes = 0;
    }
}

fn backend_output_line(row: &str) -> Line<'static> {
    if let Some(body) = row.strip_prefix("stdout │ ") {
        Line::from(vec![
            Span::styled("stdout", Style::default().fg(Color::Cyan)),
            Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
            Span::styled(body.to_string(), Style::default().fg(Color::Gray)),
        ])
    } else if let Some(body) = row.strip_prefix("stderr │ ") {
        Line::from(vec![
            Span::styled("stderr", Style::default().fg(Color::Yellow)),
            Span::styled(" │ ", Style::default().fg(Color::DarkGray)),
            Span::styled(body.to_string(), Style::default().fg(Color::LightRed)),
        ])
    } else {
        Line::from(Span::styled(
            row.to_string(),
            Style::default().fg(Color::DarkGray),
        ))
    }
}

struct BackendViewerText {
    body: Text<'static>,
    title: String,
    summary: String,
    position: String,
}

fn backend_viewer_text(state: &mut TuiState, area: Rect) -> BackendViewerText {
    let inner_width = area.width.saturating_sub(2).max(1);
    let visible_rows = area.height.saturating_sub(2).max(1) as usize;
    let rows = state.backend_body_rows_for_width(inner_width);

    let total = state.backend_outputs.len();
    let selected = state
        .selected_backend_index()
        .map(|idx| idx.saturating_add(1))
        .unwrap_or(0);
    let (call_tag, status, summary) = state
        .selected_backend_output()
        .map(|output| {
            (
                output.call_tag.clone(),
                if output.running { "running" } else { "done" }.to_string(),
                output.summary.clone(),
            )
        })
        .unwrap_or_else(|| ("—".to_string(), "idle".to_string(), String::new()));
    let body_visible_rows = visible_rows;
    state.clamp_backend_scroll(rows.len(), body_visible_rows);

    let title = clamp_chars(
        &format!(" output · {call_tag} · {status} "),
        area.width.max(1) as usize,
    );
    let position = if total > 0 {
        format!(" {selected}/{total} ")
    } else {
        " 0/0 ".to_string()
    };

    let end = rows
        .len()
        .saturating_sub(state.backend_viewer_scroll_from_bottom);
    let start = end.saturating_sub(body_visible_rows);
    let mut lines: Vec<Line<'static>> = Vec::new();
    for row in rows.iter().skip(start).take(end.saturating_sub(start)) {
        lines.push(backend_output_line(row));
    }
    while lines.len() < visible_rows {
        lines.push(Line::from(""));
    }
    BackendViewerText {
        body: Text::from(lines),
        title,
        summary,
        position,
    }
}

fn todo_overlay_text(state: &mut TuiState, width: u16, height: u16) -> (Text<'static>, String) {
    let inner_width = width.saturating_sub(2).max(1) as usize;
    let visible_rows = height.saturating_sub(2).max(1) as usize;
    let mut rows = Vec::new();

    if state.todo_items.is_empty() {
        rows.push(Line::from(""));
        rows.push(Line::from(Span::styled(
            "No todos yet.",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        let completed = state
            .todo_items
            .iter()
            .filter(|item| item.status == TodoItemStatus::Completed)
            .count();
        let in_progress = state
            .todo_items
            .iter()
            .filter(|item| item.status == TodoItemStatus::InProgress)
            .count();
        let summary = if in_progress == 0 {
            format!("{completed}/{} complete", state.todo_items.len())
        } else {
            format!(
                "{completed}/{} complete · {in_progress} in progress",
                state.todo_items.len()
            )
        };
        rows.push(Line::from(Span::styled(
            clamp_chars(&summary, inner_width),
            Style::default().fg(Color::DarkGray),
        )));
        rows.push(Line::from(""));

        let text_width = inner_width.saturating_sub(2).max(1);
        for item in &state.todo_items {
            let (mark, color) = match item.status {
                TodoItemStatus::Pending => ("○", Color::DarkGray),
                TodoItemStatus::InProgress => ("►", Color::Yellow),
                TodoItemStatus::Completed => ("✓", Color::Green),
            };
            let wrapped = wrap_plain_words_visual(&item.text, text_width);
            for (index, line) in wrapped.iter().enumerate() {
                let prefix = if index == 0 { mark } else { " " };
                rows.push(Line::from(vec![
                    Span::styled(format!("{prefix} "), Style::default().fg(color)),
                    Span::styled(
                        line.clone(),
                        if item.status == TodoItemStatus::Completed {
                            Style::default().fg(Color::DarkGray)
                        } else {
                            Style::default()
                        },
                    ),
                ]));
            }
        }
    }

    let max_scroll = rows.len().saturating_sub(visible_rows);
    state.todo_scroll = state.todo_scroll.min(max_scroll);
    let start = state.todo_scroll;
    let shown = rows
        .into_iter()
        .skip(start)
        .take(visible_rows)
        .collect::<Vec<_>>();
    let title = if state.todo_items.is_empty() {
        " Todos ".to_string()
    } else {
        format!(" Todos · {} ", state.todo_items.len())
    };
    (Text::from(shown), title)
}

fn render_todo_overlay(frame: &mut ratatui::Frame, state: &mut TuiState, area: Rect) {
    let desired_width = 76u16.min(area.width.saturating_sub(2).max(1));
    let content_rows = state.todo_items.len().saturating_add(4) as u16;
    let desired_height = content_rows
        .clamp(6, 20)
        .min(area.height.saturating_sub(2).max(1));
    let rect = centered_rect(area, desired_width, desired_height);
    let (text, title) = todo_overlay_text(state, rect.width, rect.height);
    let footer = " read-only · ↑↓/Pg scroll · Ctrl+L/Esc/q close ";
    let widget = Paragraph::new(text).block(
        Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(
                title,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ))
            .title_bottom(Line::from(Span::styled(
                clamp_chars(footer, rect.width.max(1) as usize),
                Style::default().fg(Color::DarkGray),
            )))
            .border_style(Style::default().fg(Color::Cyan)),
    );
    render_widget_safe(frame, Clear, rect);
    render_widget_safe(frame, widget, rect);
}

fn render_backend_viewer(frame: &mut ratatui::Frame, state: &mut TuiState) {
    let area = frame.area();
    render_widget_safe(frame, Clear, area);
    if area.width == 0 || area.height == 0 {
        return;
    }

    let header_height = if area.height >= 6 { 3 } else { 1 };
    let footer_height = u16::from(area.height >= 4);
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(header_height),
            Constraint::Min(1),
            Constraint::Length(footer_height),
        ])
        .split(area);
    let header_area = chunks[0];
    let output_area = chunks[1];
    let footer_area = chunks[2];
    let view = backend_viewer_text(state, output_area);

    let marker = if state
        .selected_backend_output()
        .is_some_and(|output| output.running)
    {
        SPINNER_FRAMES[(state.frame_count % SPINNER_FRAMES.len() as u64) as usize]
    } else {
        '●'
    };
    let marker_color = if marker == '●' {
        Color::Green
    } else {
        Color::Yellow
    };
    let clock = agent_active_elapsed_label(state).map(|elapsed| format!("Active {elapsed}"));
    let clock_width = clock
        .as_deref()
        .map(text_width)
        .unwrap_or_default()
        .saturating_add(usize::from(clock.is_some()))
        .min(header_area.width as usize) as u16;
    let header_chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Min(0), Constraint::Length(clock_width)])
        .split(Rect::new(
            header_area.x,
            header_area.y,
            header_area.width,
            1,
        ));
    render_widget_safe(
        frame,
        Paragraph::new(Line::from(vec![
            Span::styled(marker.to_string(), Style::default().fg(marker_color)),
            Span::styled(
                "  dext",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" · backend viewer", Style::default().fg(Color::DarkGray)),
        ])),
        header_chunks[0],
    );
    if let Some(clock) = clock {
        render_widget_safe(
            frame,
            Paragraph::new(
                Line::from(Span::styled(clock, Style::default().fg(Color::Green))).right_aligned(),
            ),
            header_chunks[1],
        );
    }
    if header_height > 1 {
        let summary_area = Rect::new(
            header_area.x,
            header_area.y.saturating_add(1),
            header_area.width,
            1,
        );
        render_widget_safe(
            frame,
            Paragraph::new(Line::from(Span::styled(
                clamp_chars(
                    if view.summary.is_empty() {
                        "Waiting for a bash command…"
                    } else {
                        &view.summary
                    },
                    summary_area.width as usize,
                ),
                Style::default().fg(Color::Gray),
            ))),
            summary_area,
        );
    }

    let output = Paragraph::new(view.body).wrap(Wrap { trim: false }).block(
        Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(
                view.title,
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))
            .title_bottom(Line::from(Span::styled(
                view.position,
                Style::default().fg(Color::DarkGray),
            )))
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    render_widget_safe(frame, output, output_area);

    if footer_height > 0 {
        let footer = Line::from(vec![
            Span::styled("Esc/q", Style::default().fg(Color::Yellow)),
            Span::styled(" close  ·  ", Style::default().fg(Color::DarkGray)),
            Span::styled("↑↓/Pg", Style::default().fg(Color::Cyan)),
            Span::styled(" scroll  ·  ", Style::default().fg(Color::DarkGray)),
            Span::styled("Tab/Shift+Tab", Style::default().fg(Color::Cyan)),
            Span::styled(" switch command", Style::default().fg(Color::DarkGray)),
        ]);
        render_widget_safe(frame, Paragraph::new(footer), footer_area);
    }
}

fn render_inspector(frame: &mut ratatui::Frame, state: &TuiState, area: Rect) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let text = inspector_lines(state, area.width, area.height);
    let widget = Paragraph::new(text).wrap(Wrap { trim: false }).block(
        Block::default()
            .borders(Borders::LEFT)
            .title(Span::styled(
                " inspector ",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ))
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    render_widget_safe(frame, Clear, area);
    render_widget_safe(frame, widget, area);
}

fn draw(frame: &mut ratatui::Frame, state: &mut TuiState) {
    let area = frame.area();
    render_widget_safe(frame, Clear, area);

    let layout = compute_layout(area, state);
    let transcript_area = layout.transcript_area;
    let input_area = layout.input_area;
    let status_area = layout.status_area;
    let inspector_area = layout.inspector_area;
    state.input_area = input_area;
    state.inspector_area = inspector_area;

    render_transcript(frame, state, transcript_area);
    if state.show_inspector {
        render_inspector(frame, state, inspector_area);
    }

    let status_lines = if state.show_status_details {
        vec![
            Line::from(status_spans(state)),
            Line::from(status_detail_spans(state)),
        ]
    } else {
        vec![Line::from(status_spans(state))]
    };
    if status_area.width > 0 && status_area.height > 0 {
        let clock = agent_active_elapsed_label(state);
        let clock_width = clock
            .as_deref()
            .map(text_width)
            .unwrap_or_default()
            .saturating_add(usize::from(clock.is_some()))
            .min(status_area.width as usize) as u16;
        let status_chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(clock_width)])
            .split(status_area);
        render_widget_safe(frame, Paragraph::new(status_lines), status_chunks[0]);
        if let Some(clock) = clock {
            render_widget_safe(
                frame,
                Paragraph::new(
                    Line::from(Span::styled(clock, Style::default().fg(Color::Green)))
                        .right_aligned(),
                ),
                status_chunks[1],
            );
        }
    }

    let prompt_style = if (state.input.is_empty() && state.input_display_override.is_none())
        || (state.agent_busy && state.pending_perm.is_none())
    {
        Style::default().fg(Color::DarkGray)
    } else {
        Style::default()
    };

    let wrap_cols = input_area.width.saturating_sub(2).max(1) as usize;
    let editor_text = input_editor_text(state);
    let display_cursor = input_display_cursor(state);
    let (wrapped, cursor_row, cursor_col) =
        wrap_input_visual(editor_text.as_ref(), display_cursor, wrap_cols);
    let inner_rows = input_area.height.saturating_sub(2).max(1) as usize;
    let text_rows_visible = inner_rows;

    let mut start_row = 0usize;
    if wrapped.len() > text_rows_visible {
        start_row = cursor_row.saturating_sub(text_rows_visible.saturating_sub(1));
        let max_start = wrapped.len().saturating_sub(text_rows_visible);
        start_row = start_row.min(max_start);
    }
    let end_row = (start_row + text_rows_visible).min(wrapped.len());

    let mut lines: Vec<Line> = wrapped[start_row..end_row]
        .iter()
        .map(|line| Line::from(Span::styled(line.clone(), prompt_style)))
        .collect();
    while lines.len() < text_rows_visible {
        lines.push(Line::from(""));
    }
    let hint = input_hint_text(state);
    let mut block = Block::default()
        .borders(Borders::ALL)
        .border_style(input_border_style(state));
    if !state.status.trim().is_empty() && !matches!(state.status.as_str(), "ready" | "thinking") {
        let status = single_line_display_text(&state.status);
        let title = clamp_chars(status.trim(), input_area.width.saturating_sub(4) as usize);
        if !title.is_empty() {
            block = block.title(Span::styled(
                format!(" {title} "),
                Style::default().fg(Color::Cyan),
            ));
        }
    }
    if !hint.is_empty() {
        block = block.title_bottom(
            Line::from(Span::styled(hint, Style::default().fg(Color::DarkGray))).right_aligned(),
        );
    }
    let input = Paragraph::new(lines).block(block);
    render_widget_safe(frame, input, input_area);

    if state.pending_local_auth.is_none()
        && state.pending_perm.is_none()
        && !state.show_help
        && !state.show_todos
        && state.resume_picker.is_none()
        && state.path_picker.is_none()
        && state.resume_request.is_none()
        && !state.resume_loading
        && input_area.width > 0
        && input_area.height > 0
    {
        let cursor_row_vis = cursor_row.saturating_sub(start_row) as u16;
        let max_cx = input_area.x + input_area.width.saturating_sub(2);
        let max_cy = input_area.y + input_area.height.saturating_sub(2);
        let cx = (input_area.x + 1 + cursor_col as u16).min(max_cx);
        let cy = (input_area.y + cursor_row_vis + 1).min(max_cy);
        frame.set_cursor_position((cx, cy));
    }

    if state.show_todos && state.pending_local_auth.is_none() && state.pending_perm.is_none() {
        render_todo_overlay(frame, state, area);
    }
    if state.path_picker.is_some()
        && state.pending_local_auth.is_none()
        && state.pending_perm.is_none()
    {
        render_path_picker(frame, state, area);
    }
    if state.resume_picker.is_some()
        && state.pending_local_auth.is_none()
        && state.pending_perm.is_none()
    {
        render_resume_picker(frame, state, area);
    }

    if state.show_help && state.pending_local_auth.is_none() && state.pending_perm.is_none() {
        render_help_overlay(frame, state, area);
    }

    if state.pending_local_auth.is_some() {
        render_local_auth_overlay(frame, state, area);
    }

    if slash_popup_visible(state) {
        let completions = slash_completions(&state.input);
        if let Some(layout) = slash_popup_layout(area, input_area, &completions) {
            let (sel, scroll) = state
                .sync_slash_completion_window(completions.len(), layout.visible_count)
                .unwrap_or((0, 0));
            let visible = completions
                .iter()
                .enumerate()
                .skip(scroll)
                .take(layout.visible_count);
            let mut popup_lines: Vec<Line> = Vec::new();
            for (i, comp) in visible {
                let is_sel = i == sel;
                let cmd_style = if is_sel {
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(Color::Cyan)
                };
                let hint_style = if is_sel {
                    Style::default().fg(Color::Black).bg(Color::Cyan)
                } else {
                    Style::default().fg(Color::DarkGray)
                };
                let padding = layout
                    .name_width
                    .saturating_add(1)
                    .saturating_sub(text_width(comp.text.as_str()));
                let padded = format!("{}{}", comp.text, " ".repeat(padding));
                let mut spans = vec![
                    Span::styled(padded, cmd_style),
                    Span::styled(&comp.hint, hint_style),
                ];
                if comp.hint.is_empty() {
                    spans.pop();
                }
                popup_lines.push(Line::from(spans));
            }
            let hint = if completions.len() > layout.visible_count {
                format!(
                    " ↑↓ select · Tab accept · {}/{} ",
                    sel + 1,
                    completions.len()
                )
            } else {
                " ↑↓ select · Tab accept ".to_string()
            };
            let popup_widget = Paragraph::new(popup_lines).block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(Span::styled(hint, Style::default().fg(Color::DarkGray)))
                    .border_style(Style::default().fg(Color::DarkGray)),
            );
            render_widget_safe(frame, Clear, layout.rect);
            render_widget_safe(frame, popup_widget, layout.rect);
        }
    }
}

fn local_auth_input_status(_state: &TuiState) -> String {
    "local auth input updated; Enter submits".to_string()
}

fn start_path_picker(state: &mut TuiState) {
    state.path_request_id = state.path_request_id.wrapping_add(1);
    let root = state.sandbox_path.clone();
    state.show_help = false;
    state.show_todos = false;
    state.path_picker = Some(PathPicker {
        directory: root.clone(),
        root,
        request_id: state.path_request_id,
        loading: true,
        scan_started: false,
        cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        truncated: false,
        choices: Vec::new(),
        matches: Vec::new(),
        match_count: 0,
        query: String::new(),
        selected: 0,
        scroll: 0,
    });
}

fn browse_path_picker(state: &mut TuiState, directory: PathBuf) {
    state.path_request_id = state.path_request_id.wrapping_add(1);
    if let Some(picker) = state.path_picker.as_mut() {
        picker.cancelled.store(true, Ordering::Relaxed);
        picker.cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        picker.directory = directory;
        picker.request_id = state.path_request_id;
        picker.loading = true;
        picker.scan_started = false;
        picker.truncated = false;
        picker.query.clear();
        picker.choices.clear();
        picker.matches.clear();
        picker.match_count = 0;
        picker.selected = 0;
        picker.scroll = 0;
    }
}

fn insert_picked_path(state: &mut TuiState, path: &Path) {
    if !path_within_picker_root(&state.sandbox_path, path) {
        state.status = "path changed or no longer within the project".to_string();
        return;
    }
    let Ok(relative) = path.strip_prefix(&state.sandbox_path) else {
        return;
    };
    let Some(raw) = relative.to_str() else {
        return;
    };
    #[cfg(not(windows))]
    let raw = raw.to_owned();
    #[cfg(windows)]
    let raw = raw.replace('\\', "/");
    let text = if raw.chars().any(char::is_whitespace) || raw.contains('`') {
        let marker = "`".repeat(raw.chars().filter(|c| *c == '`').count() + 1);
        format!("{marker}{raw}{marker}")
    } else {
        raw
    };
    state.insert_input_str(&text);
    state.refresh_input_display_override();
    state.reset_slash_completion_selection();
    state.path_picker = None;
    state.status = "path inserted · draft not sent".to_string();
}

fn handle_path_picker_key(state: &mut TuiState, key: KeyEvent) -> bool {
    let Some(picker) = state.path_picker.as_mut() else {
        return false;
    };
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META);
    if ctrl && matches!(key.code, KeyCode::Char('c' | 'd')) {
        state.path_picker = None;
        return false;
    }
    match key.code {
        KeyCode::Esc => state.path_picker = None,
        KeyCode::Up => picker.selected = picker.selected.saturating_sub(1),
        KeyCode::Down => {
            picker.selected = (picker.selected + 1).min(picker.matches.len().saturating_sub(1))
        }
        KeyCode::PageUp => picker.selected = picker.selected.saturating_sub(6),
        KeyCode::PageDown => {
            picker.selected = (picker.selected + 6).min(picker.matches.len().saturating_sub(1))
        }
        KeyCode::Home => picker.selected = 0,
        KeyCode::End => picker.selected = picker.matches.len().saturating_sub(1),
        KeyCode::Left => {
            if picker.directory != picker.root {
                let parent = picker.directory.parent().map(Path::to_path_buf);
                if let Some(parent) = parent.filter(|path| path.starts_with(&picker.root)) {
                    browse_path_picker(state, parent);
                }
            }
        }
        KeyCode::Right if !picker.loading => {
            let path = picker
                .matches
                .get(picker.selected)
                .and_then(|&index| picker.choices.get(index))
                .filter(|choice| choice.directory)
                .map(|choice| choice.path.clone());
            if let Some(path) = path {
                if path_within_picker_root(&picker.root, &path) && path.is_dir() {
                    browse_path_picker(state, path);
                } else {
                    state.status = "directory changed; choose another".to_string();
                }
            }
        }
        KeyCode::Enter if !picker.loading && key.modifiers.is_empty() => {
            let path = picker
                .matches
                .get(picker.selected)
                .and_then(|&index| picker.choices.get(index))
                .map(|choice| choice.path.clone());
            if let Some(path) = path {
                insert_picked_path(state, &path);
            }
        }
        KeyCode::Backspace => {
            picker.query.pop();
            picker.filter();
        }
        KeyCode::Char(ch)
            if !key.modifiers.intersects(
                KeyModifiers::CONTROL
                    | KeyModifiers::ALT
                    | KeyModifiers::SUPER
                    | KeyModifiers::META,
            ) && !ch.is_control()
                && picker.query.len() < 256 =>
        {
            picker.query.push(ch);
            picker.filter();
        }
        _ => {}
    }
    true
}

fn handle_paste(state: &mut TuiState, mut pasted: String) {
    if pasted.is_empty() {
        return;
    }
    if state.backend_viewer_open {
        clear_secret_string(&mut pasted);
        state.status = "backend viewer open; paste ignored".to_string();
        return;
    }
    if state.pending_local_auth.is_some() {
        let submit = pasted.ends_with('\n') || pasted.ends_with('\r');
        let content = pasted.trim_end_matches(['\r', '\n']);
        let sudo = state
            .pending_local_auth
            .as_ref()
            .is_some_and(|pending| pending.tool == "bash");
        if content.contains(['\r', '\n', '\0'])
            || (sudo && state.local_auth_input.len().saturating_add(content.len()) > 500)
        {
            clear_secret_string(&mut pasted);
            state.status = "local auth paste rejected: single line, sudo limit 500 bytes".into();
            return;
        }
        state.local_auth_input.push_str(content);
        clear_secret_string(&mut pasted);
        if submit {
            submit_local_auth_secret(state);
        } else {
            state.status = local_auth_input_status(state);
        }
        return;
    }
    if state.login_input_active() {
        state.insert_login_input_str(&pasted);
        clear_secret_string(&mut pasted);
        state.status = "login credentials ready · Enter submits locally".to_string();
        return;
    }
    if state.pending_perm.is_some()
        || state.show_todos
        || state.show_help
        || state.resume_request.is_some()
        || state.resume_picker.is_some()
        || state.path_picker.is_some()
        || state.resume_loading
    {
        clear_secret_string(&mut pasted);
        state.status = "overlay open; paste ignored".to_string();
        return;
    }
    if state.agent_busy && crate::text_is_potential_local_secret(&pasted) {
        state.queue(Line_::Warn(
            "paste withheld: wait for the yellow local auth box, then paste the token/password there; chat input is never used for secrets".to_string(),
        ));
        clear_secret_string(&mut pasted);
        state.status = "local secret paste withheld".to_string();
        return;
    }
    let secret_looking = crate::text_is_potential_local_secret(&pasted);
    let start = state.cursor;
    state.insert_input_str(&pasted);
    let end = state.cursor;
    if state.move_composer_to_login_input_if_secret() {
        clear_secret_string(&mut pasted);
        state.status = "login credentials ready · Enter submits locally".to_string();
        state.clear_slash_completion_selection();
        return;
    }
    if secret_looking {
        state.status =
            "pasted text looks like a credential; submitting will ask for confirmation".to_string();
    }
    let words = count_words(&pasted);
    if words > PASTE_WORD_THRESHOLD {
        state
            .input_preview_spans
            .push(InputPreviewSpan { start, end, words });
    }
    state.refresh_input_display_override();
    if state.input_display_override.is_some() {
        state.status = "large paste collapsed in editor".to_string();
    }
    state.reset_slash_completion_selection();
}

fn handle_mouse(state: &mut TuiState, mouse: MouseEvent) {
    if state.backend_viewer_open {
        match mouse.kind {
            MouseEventKind::ScrollUp => state.scroll_backend_viewer(1),
            MouseEventKind::ScrollDown => state.scroll_backend_viewer(-1),
            _ => {}
        }
        return;
    }
    if let Some(picker) = state.path_picker.as_mut() {
        match mouse.kind {
            MouseEventKind::ScrollUp => picker.selected = picker.selected.saturating_sub(1),
            MouseEventKind::ScrollDown => {
                picker.selected = (picker.selected + 1).min(picker.matches.len().saturating_sub(1))
            }
            _ => {}
        }
        return;
    }
    if let Some(picker) = state.resume_picker.as_mut() {
        if state.resume_request.is_none() {
            match mouse.kind {
                MouseEventKind::ScrollUp => picker.selected = picker.selected.saturating_sub(1),
                MouseEventKind::ScrollDown => {
                    picker.selected =
                        (picker.selected + 1).min(picker.row_count(false).saturating_sub(1))
                }
                _ => {}
            }
        }
        return;
    }
    if state.resume_request.is_some() || state.resume_loading {
        return;
    }
    if state.show_help {
        match mouse.kind {
            MouseEventKind::ScrollUp => state.help_scroll = state.help_scroll.saturating_sub(1),
            MouseEventKind::ScrollDown => state.help_scroll = state.help_scroll.saturating_add(1),
            _ => {}
        }
        return;
    }
    if state.show_todos {
        match mouse.kind {
            MouseEventKind::ScrollUp => state.scroll_todo_view(-1),
            MouseEventKind::ScrollDown => state.scroll_todo_view(1),
            _ => {}
        }
    }
}

fn queue_runtime_effort_control(
    state: &mut TuiState,
    runtime_control_input: &tokio::sync::mpsc::UnboundedSender<String>,
    step: i8,
) {
    let command = if step < 0 {
        "/effort prev"
    } else {
        "/effort next"
    };
    state.status = if runtime_control_input.send(command.to_string()).is_ok() {
        "runtime control queued".to_string()
    } else {
        "runtime control unavailable".to_string()
    };
}

fn submit_local_auth_secret(state: &mut TuiState) {
    let Some(pending) = state.pending_local_auth.take() else {
        return;
    };
    if state.local_auth_input.is_empty() {
        state.pending_local_auth = Some(pending);
        state.status = "enter the secret or Esc cancel".to_string();
        return;
    }
    let secret = std::mem::take(&mut state.local_auth_input);
    match pending.responder.send(LocalAuthSecret::Secret(secret)) {
        Ok(()) => {
            state.status = format!("local auth submitted for {}", pending.tool);
        }
        Err(err) => {
            if let LocalAuthSecret::Secret(mut unsent) = err {
                clear_secret_string(&mut unsent);
            }
            state.status = format!("local auth unavailable for {}", pending.tool);
        }
    }
}

fn cancel_local_auth_secret(state: &mut TuiState) {
    if let Some(pending) = state.pending_local_auth.take() {
        clear_secret_string(&mut state.local_auth_input);
        let _ = pending.responder.send(LocalAuthSecret::Canceled);
        state.status = format!("local auth canceled for {}", pending.tool);
    }
}

fn handle_local_auth_key(state: &mut TuiState, key: KeyEvent) -> bool {
    if state.pending_local_auth.is_none() {
        return false;
    }
    let is_ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META);
    match (key.code, key.modifiers) {
        (KeyCode::Enter, _) => submit_local_auth_secret(state),
        (KeyCode::Esc, _) => cancel_local_auth_secret(state),
        (KeyCode::Char('c'), _) if is_ctrl => cancel_local_auth_secret(state),
        (KeyCode::Char('v'), _) if is_ctrl => {
            state.status =
                "use terminal paste shortcut (Ctrl+Shift+V/right-click); Ctrl+V is not paste"
                    .to_string();
        }
        (KeyCode::Char('u'), _) if is_ctrl => {
            clear_secret_string(&mut state.local_auth_input);
            state.status = "local auth input cleared".to_string();
        }
        (KeyCode::Backspace, _) => {
            if let Some((last, _)) = state.local_auth_input.char_indices().next_back() {
                unsafe {
                    state.local_auth_input.as_mut_vec()[last..].fill(0);
                }
                state.local_auth_input.truncate(last);
            }
            state.status = local_auth_input_status(state);
        }
        (KeyCode::Delete, _) => {
            state.status = "local auth input hidden".to_string();
        }
        (KeyCode::Char(c), m)
            if !m.intersects(
                KeyModifiers::CONTROL
                    | KeyModifiers::ALT
                    | KeyModifiers::SUPER
                    | KeyModifiers::META,
            ) =>
        {
            let sudo = state
                .pending_local_auth
                .as_ref()
                .is_some_and(|pending| pending.tool == "bash");
            if c.is_control() || (sudo && state.local_auth_input.len() + c.len_utf8() > 500) {
                state.status = "local auth input rejected: sudo limit 500 bytes".into();
            } else {
                state.local_auth_input.push(c);
                state.status = local_auth_input_status(state);
            }
        }
        _ => {}
    }
    true
}

fn handle_login_input_key(
    state: &mut TuiState,
    key: KeyEvent,
    agent_input: &tokio::sync::mpsc::UnboundedSender<FromTui>,
) -> bool {
    if !state.login_input_active() {
        return false;
    }
    let is_ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META);
    match (key.code, key.modifiers) {
        (KeyCode::Enter, m) if m.contains(KeyModifiers::SHIFT) || m.contains(KeyModifiers::ALT) => {
            state.insert_login_input_str("\n");
            state.status = "login credentials ready · Enter submits locally".to_string();
        }
        (KeyCode::Enter, _) => {
            if state.login_input.trim().is_empty() {
                state.status = "paste credentials or press Esc to cancel".to_string();
            } else {
                let non_secret_command = login_input_is_non_secret_command(state);
                let text = state.take_login_input();
                state.set_agent_busy(true);
                state.status = if non_secret_command {
                    "running login command…".to_string()
                } else {
                    "authenticating locally…".to_string()
                };
                state.clear_slash_completion_selection();
                if crate::is_login_cancel_command(&text) {
                    crate::provider::interrupt_active_oauth_login();
                    let _ = agent_input.send(FromTui::LoginCancel);
                } else if non_secret_command {
                    let _ = agent_input.send(FromTui::Submit {
                        text,
                        pane_width: state.transcript_area.width,
                    });
                } else {
                    let _ = agent_input.send(FromTui::LoginInput(text));
                }
            }
        }
        (KeyCode::Esc, _) | (KeyCode::Char('c'), _) if key.code == KeyCode::Esc || is_ctrl => {
            if state.login_input.is_empty() && state.pending_login_provider.is_some() {
                crate::provider::interrupt_active_oauth_login();
                state.status = "canceling login…".to_string();
                let _ = agent_input.send(FromTui::LoginCancel);
            } else {
                state.clear_login_input();
                state.status = if state.pending_login_provider.is_some() {
                    "login input cleared · Esc again cancels".to_string()
                } else {
                    "login input cleared".to_string()
                };
            }
        }
        (KeyCode::Char('v'), _) if is_ctrl => {
            state.status =
                "use terminal paste shortcut (Ctrl+Shift+V/right-click); Ctrl+V is not paste"
                    .to_string();
        }
        (KeyCode::Char('u'), _) if is_ctrl => {
            state.clear_login_input();
            state.status = "login input cleared".to_string();
        }
        (KeyCode::Backspace, _) => {
            if state.login_cursor > 0 {
                let previous = state.login_input[..state.login_cursor]
                    .chars()
                    .last()
                    .map(|ch| ch.len_utf8())
                    .unwrap_or(0);
                let start = state.login_cursor - previous;
                state.remove_login_input_range(start, state.login_cursor);
                state.login_cursor = start;
            }
        }
        (KeyCode::Delete, _) => {
            if state.login_cursor < state.login_input.len() {
                let next = state.login_input[state.login_cursor..]
                    .chars()
                    .next()
                    .map(|ch| ch.len_utf8())
                    .unwrap_or(0);
                state.remove_login_input_range(state.login_cursor, state.login_cursor + next);
            }
        }
        (KeyCode::Left, _) => {
            if state.login_cursor > 0 {
                let previous = state.login_input[..state.login_cursor]
                    .chars()
                    .last()
                    .map(|ch| ch.len_utf8())
                    .unwrap_or(0);
                state.login_cursor -= previous;
            }
        }
        (KeyCode::Right, _) => {
            if state.login_cursor < state.login_input.len() {
                let next = state.login_input[state.login_cursor..]
                    .chars()
                    .next()
                    .map(|ch| ch.len_utf8())
                    .unwrap_or(0);
                state.login_cursor += next;
            }
        }
        (KeyCode::Home, _) => state.login_cursor = 0,
        (KeyCode::End, _) => state.login_cursor = state.login_input.len(),
        (KeyCode::Char(c), m)
            if !m.intersects(
                KeyModifiers::CONTROL
                    | KeyModifiers::ALT
                    | KeyModifiers::SUPER
                    | KeyModifiers::META,
            ) =>
        {
            let mut encoded = [0u8; 4];
            state.insert_login_input_str(c.encode_utf8(&mut encoded));
            state.status = "login credentials ready · Enter submits locally".to_string();
        }
        _ => {}
    }
    true
}

fn handle_backend_viewer_key(state: &mut TuiState, key: KeyEvent) -> bool {
    if !state.backend_viewer_open {
        return false;
    }
    let is_ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META);
    match (key.code, key.modifiers) {
        (KeyCode::Char('c'), _) | (KeyCode::Char('d'), _) if is_ctrl => return false,
        (KeyCode::Esc, _) | (KeyCode::Char('q'), _) | (KeyCode::Char('Q'), _) => {
            state.close_backend_viewer()
        }
        (KeyCode::Char('b'), _) if is_ctrl => state.close_backend_viewer(),
        (KeyCode::Up, _) => state.scroll_backend_viewer(1),
        (KeyCode::Down, _) => state.scroll_backend_viewer(-1),
        (KeyCode::PageUp, _) => state.scroll_backend_viewer(10),
        (KeyCode::PageDown, _) => state.scroll_backend_viewer(-10),
        (KeyCode::Home, _) => state.scroll_backend_viewer(isize::MAX / 4),
        (KeyCode::End, _) => state.backend_viewer_scroll_from_bottom = 0,
        (KeyCode::Tab, _) | (KeyCode::Char('n'), _) | (KeyCode::Char('N'), _) => {
            state.cycle_backend_selection(1)
        }
        (KeyCode::BackTab, _) | (KeyCode::Char('p'), _) | (KeyCode::Char('P'), _) => {
            state.cycle_backend_selection(-1)
        }
        _ => {}
    }
    true
}

fn handle_resume_picker_key(
    state: &mut TuiState,
    key: KeyEvent,
    agent_input: &tokio::sync::mpsc::UnboundedSender<FromTui>,
) -> bool {
    if key.modifiers.contains(KeyModifiers::CONTROL) && matches!(key.code, KeyCode::Char('c' | 'd'))
    {
        state.close_resume_picker();
        return false;
    }
    if state.resume_request.is_some() {
        if key.code == KeyCode::Esc {
            state.close_resume_picker();
            state.status = "session selection cancelled".to_string();
        }
        return true;
    }
    let Some(picker) = state.resume_picker.as_mut() else {
        return false;
    };
    let count = picker.row_count(false);
    if count == 0 {
        state.resume_picker = None;
        return true;
    }
    match key.code {
        KeyCode::Esc => {
            state.resume_picker = None;
            state.status = "session selection cancelled".to_string();
        }
        KeyCode::Up => picker.selected = picker.selected.saturating_sub(1),
        KeyCode::Down => picker.selected = picker.selected.saturating_add(1).min(count - 1),
        KeyCode::PageUp => picker.selected = picker.selected.saturating_sub(6),
        KeyCode::PageDown => picker.selected = picker.selected.saturating_add(6).min(count - 1),
        KeyCode::Home => picker.selected = 0,
        KeyCode::End => picker.selected = count - 1,
        KeyCode::Enter if key.modifiers.is_empty() && picker.selected == picker.choices.len() => {
            if let Some(discovery) = picker.remaining.take() {
                let (id, cancelled) = state.start_resume_request();
                if agent_input
                    .send(FromTui::ResumeMore(id, discovery, cancelled))
                    .is_err()
                {
                    state.close_resume_picker();
                    state.status = "session selection unavailable".to_string();
                }
            }
        }
        KeyCode::Enter if key.modifiers.is_empty() => {
            let choice = &picker.choices[picker.selected];
            let path = choice.path.clone();
            let label = single_line_display_text(&choice.label);
            if agent_input.send(FromTui::ResumeSelected(path)).is_ok() {
                state.queue(Line_::User(format!("/resume [{label}]")));
                state.clear_input();
                state.clear_slash_completion_selection();
                state.resume_picker = None;
                state.resume_loading = true;
                state.status = "resuming session".to_string();
            } else {
                state.resume_picker = None;
                state.status = "session selection unavailable".to_string();
            }
        }
        _ => {}
    }
    true
}

fn handle_help_key(state: &mut TuiState, key: KeyEvent) -> bool {
    if !state.show_help {
        return false;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && matches!(key.code, KeyCode::Char('c' | 'd')) {
        return false;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('?') | KeyCode::F(1) => state.show_help = false,
        KeyCode::Up => state.help_scroll = state.help_scroll.saturating_sub(1),
        KeyCode::Down => state.help_scroll = state.help_scroll.saturating_add(1),
        KeyCode::PageUp => state.help_scroll = state.help_scroll.saturating_sub(6),
        KeyCode::PageDown => state.help_scroll = state.help_scroll.saturating_add(6),
        KeyCode::Home => state.help_scroll = 0,
        KeyCode::End => state.help_scroll = usize::MAX,
        _ => {}
    }
    true
}

fn handle_todo_view_key(state: &mut TuiState, key: KeyEvent) -> bool {
    if !state.show_todos {
        return false;
    }
    let is_ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META);
    match (key.code, key.modifiers) {
        (KeyCode::Char('c'), _) | (KeyCode::Char('d'), _) if is_ctrl => return false,
        (KeyCode::Esc, _)
        | (KeyCode::Char('q'), _)
        | (KeyCode::Char('Q'), _)
        | (KeyCode::Char('l'), _)
            if key.code != KeyCode::Char('l') || is_ctrl =>
        {
            state.toggle_todo_view();
        }
        (KeyCode::Up, _) => state.scroll_todo_view(-1),
        (KeyCode::Down, _) => state.scroll_todo_view(1),
        (KeyCode::PageUp, _) => state.scroll_todo_view(-10),
        (KeyCode::PageDown, _) => state.scroll_todo_view(10),
        (KeyCode::Home, _) => state.todo_scroll = 0,
        (KeyCode::End, _) => state.todo_scroll = usize::MAX,
        _ => {}
    }
    true
}

fn handle_key(
    state: &mut TuiState,
    key: KeyEvent,
    agent_input: &tokio::sync::mpsc::UnboundedSender<FromTui>,
    runtime_control_input: &tokio::sync::mpsc::UnboundedSender<String>,
    steering_input: &tokio::sync::mpsc::UnboundedSender<String>,
    interrupt: &Arc<std::sync::atomic::AtomicBool>,
) {
    if key.kind != KeyEventKind::Press {
        return;
    }
    if handle_backend_viewer_key(state, key) {
        return;
    }
    if handle_local_auth_key(state, key) {
        return;
    }
    state.move_composer_to_login_input_if_secret();
    if handle_login_input_key(state, key, agent_input) {
        return;
    }
    if state.pending_perm.is_some() {
        let default_choice = state
            .pending_perm
            .as_ref()
            .map(|pending| pending.tier.default_choice())
            .unwrap_or(Choice::Deny);
        let plain_choice_key = |modifiers: KeyModifiers| {
            !modifiers.intersects(
                KeyModifiers::CONTROL
                    | KeyModifiers::ALT
                    | KeyModifiers::SUPER
                    | KeyModifiers::META,
            )
        };
        let choice = match (key.code, key.modifiers) {
            (KeyCode::Char('c'), modifiers) if modifiers.contains(KeyModifiers::CONTROL) => {
                interrupt.store(true, Ordering::SeqCst);
                Some(Choice::Deny)
            }
            (KeyCode::Char('y') | KeyCode::Char('Y'), modifiers) if plain_choice_key(modifiers) => {
                Some(Choice::Once)
            }
            (KeyCode::Char('a') | KeyCode::Char('A'), modifiers) if plain_choice_key(modifiers) => {
                Some(Choice::Always)
            }
            (KeyCode::Char('n') | KeyCode::Char('N'), modifiers) if plain_choice_key(modifiers) => {
                Some(Choice::Deny)
            }
            (KeyCode::Esc, _) => Some(Choice::Deny),
            (KeyCode::Enter, modifiers) if plain_choice_key(modifiers) => Some(default_choice),
            _ => None,
        };
        if let Some(choice) = choice
            && let Some(pending) = state.pending_perm.take()
        {
            state.queue(Line_::PermissionResult {
                command: pending.audit_label.clone(),
                approved: !matches!(choice, Choice::Deny),
                always: matches!(choice, Choice::Always),
            });
            let _ = pending.responder.send(choice);
            match choice {
                Choice::Deny => {
                    state.status = "thinking".to_string();
                }
                Choice::Once | Choice::Always => {
                    state.status = format!("running {}", pending.tool);
                }
            }
        }
        return;
    }
    if state.resume_loading
        && !matches!((key.code, key.modifiers),
            (KeyCode::Char('c' | 'd'), modifiers) if modifiers.contains(KeyModifiers::CONTROL))
    {
        return;
    }
    if handle_path_picker_key(state, key)
        || handle_resume_picker_key(state, key, agent_input)
        || handle_todo_view_key(state, key)
        || handle_help_key(state, key)
    {
        return;
    }
    let is_ctrl = |m: KeyModifiers| {
        m.contains(KeyModifiers::CONTROL)
            && !m.intersects(KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::META)
    };
    match (key.code, key.modifiers) {
        (KeyCode::Char('c'), m) if is_ctrl(m) => {
            if state.agent_busy {
                crate::provider::interrupt_active_oauth_login();
                if interrupt.swap(true, Ordering::SeqCst) {
                    state.quit = true;
                    let _ = agent_input.send(FromTui::Quit);
                } else {
                    state.status = "interrupting… Ctrl+C again quits".to_string();
                }
            } else if state.input.is_empty() {
                crate::provider::interrupt_active_oauth_login();
                state.quit = true;
                let _ = agent_input.send(FromTui::Quit);
            } else {
                state.clear_input();
                state.clear_slash_completion_selection();
                state.status = "input cleared (Ctrl+C again to quit)".to_string();
            }
        }
        (KeyCode::Char('d'), m) if is_ctrl(m) => {
            crate::provider::interrupt_active_oauth_login();
            state.quit = true;
            let _ = agent_input.send(FromTui::Quit);
        }
        (KeyCode::Char('p'), m) if is_ctrl(m) => {
            if state.resume_request.is_none()
                && !state.resume_loading
                && state.resume_picker.is_none()
            {
                start_path_picker(state);
            }
        }
        (KeyCode::Char('e'), m) if is_ctrl(m) => {
            if state.agent_busy {
                queue_runtime_effort_control(state, runtime_control_input, 1);
            } else {
                let _ = agent_input.send(FromTui::CycleEffort(1));
            }
        }
        (KeyCode::F(1), _) => {
            state.show_help = !state.show_help;
            state.help_scroll = 0;
            state.show_todos = false;
        }
        (KeyCode::Char('?'), m)
            if !m.contains(KeyModifiers::CONTROL)
                && !m.contains(KeyModifiers::ALT)
                && state.input.is_empty() =>
        {
            state.show_help = !state.show_help;
            state.help_scroll = 0;
            state.show_todos = false;
        }
        (KeyCode::Char('o'), m) if is_ctrl(m) => {
            if let Some(block) = state.last_expandable.as_ref() {
                let name = block.name.clone();
                let next_expanded = !block.expanded;
                let updated_pending =
                    set_last_tool_expanded(&mut state.pending_insert, &name, next_expanded);
                let updated_retry =
                    set_last_tool_expanded(&mut state.prepared_insert_retry, &name, next_expanded);
                let updated_transcript =
                    set_last_tool_expanded(&mut state.transcript, &name, next_expanded);
                if updated_pending || updated_retry || updated_transcript {
                    state.transcript_needs_rebuild |= updated_transcript;
                    state.status = if next_expanded {
                        "expanded".to_string()
                    } else {
                        "collapsed".to_string()
                    };
                    if let Some(block) = state.last_expandable.as_mut() {
                        block.expanded = next_expanded;
                    }
                }
            }
        }
        (KeyCode::Char('b'), m) if is_ctrl(m) => {
            state.open_backend_viewer();
        }
        (KeyCode::Char('l'), m) if is_ctrl(m) => {
            state.toggle_todo_view();
        }
        (KeyCode::Char('t'), m) if is_ctrl(m) => {
            state.show_status_details = !state.show_status_details;
            state.status = if state.show_status_details {
                "status details visible".to_string()
            } else {
                "status details hidden".to_string()
            };
        }
        (KeyCode::Char('i'), m) if is_ctrl(m) => {
            state.show_inspector = !state.show_inspector;
            state.status = if state.show_inspector {
                "inspector visible".to_string()
            } else {
                "inspector hidden".to_string()
            };
        }
        (KeyCode::Char('v'), m) if is_ctrl(m) => {
            state.verbose = !state.verbose;
            state.sync_active_thinking_visibility();
            state.status = if state.verbose {
                "thinking visible".to_string()
            } else {
                "thinking hidden".to_string()
            };
        }
        (KeyCode::Esc, _) => {
            if state.show_help {
                state.show_help = false;
            } else if state.show_inspector {
                state.show_inspector = false;
                state.status = "inspector hidden".to_string();
            } else if state.agent_busy {
                if state.input.trim().is_empty() {
                    crate::provider::interrupt_active_oauth_login();
                    interrupt.store(true, Ordering::SeqCst);
                    state.status = "interrupting… (Ctrl+C twice to quit)".to_string();
                } else {
                    state.clear_input();
                    state.clear_slash_completion_selection();
                    state.status = "input cleared; Esc again interrupts".to_string();
                }
            } else if state.background_compaction.is_some() {
                interrupt.store(true, Ordering::SeqCst);
                state.status = "cancelling background summary".into();
            } else if !state.input.is_empty() {
                state.clear_input();
                state.clear_slash_completion_selection();
                state.status = "input cleared".to_string();
            }
        }
        (KeyCode::Tab, _) => {
            if !state.accept_slash_completion() {
                if state.agent_busy {
                    queue_runtime_effort_control(state, runtime_control_input, 1);
                } else {
                    let _ = agent_input.send(FromTui::CycleEffort(1));
                }
            }
        }
        (KeyCode::BackTab, _) => {
            if state.move_slash_completion_selection(-1) {
                let _ = state.accept_slash_completion();
            } else if state.agent_busy {
                queue_runtime_effort_control(state, runtime_control_input, -1);
            } else {
                let _ = agent_input.send(FromTui::CycleEffort(-1));
            }
        }
        (KeyCode::Enter, m) if m.contains(KeyModifiers::SHIFT) || m.contains(KeyModifiers::ALT) => {
            state.insert_input_char('\n');
            state.refresh_input_display_override();
        }
        (KeyCode::Enter, _) => {
            let text = crate::normalize_user_input_path(&state.input);
            if text.trim().is_empty() {
                return;
            }
            if !state.agent_busy && text.trim() == "/resume" {
                let (id, cancelled) = state.start_resume_request();
                state.status = "loading saved sessions…".to_string();
                if agent_input
                    .send(FromTui::ResumeChoices(id, cancelled))
                    .is_err()
                {
                    state.close_resume_picker();
                    state.status = "session picker unavailable".to_string();
                }
                return;
            }
            if crate::is_login_cancel_command(&text) {
                crate::provider::interrupt_active_oauth_login();
                state.clear_input();
                state.clear_slash_completion_selection();
                let _ = agent_input.send(FromTui::LoginCancel);
                return;
            }
            if state.agent_busy && state.pending_perm.is_none() {
                if let Some(commands) = parse_active_runtime_control_sequence(&text) {
                    let mut queued = false;
                    for command in commands {
                        if runtime_control_input.send(command).is_ok() {
                            queued = true;
                        }
                    }
                    state.status = if queued {
                        "runtime control queued".to_string()
                    } else {
                        "runtime control unavailable".to_string()
                    };
                    state.clear_input();
                    state.clear_slash_completion_selection();
                    return;
                }
                if crate::text_is_potential_local_secret(&text) {
                    state.queue(Line_::Warn(
                        "input withheld: wait for the yellow local auth box, then paste the token/password there; chat input is never used for secrets".to_string(),
                    ));
                    state.clear_input();
                    state.clear_slash_completion_selection();
                    state.status = "local secret withheld from provider".to_string();
                    return;
                }
                if crate::is_slash_command(&text) {
                    state.queue(Line_::Warn(crate::unsupported_busy_slash_message(&text)));
                    state.clear_input();
                    state.clear_slash_completion_selection();
                    state.status = "slash command waits until idle".to_string();
                    return;
                }
                state.queue(Line_::Steering(text.clone()));
                if steering_input.send(text).is_ok() {
                    state.status = "queued for next safe boundary".to_string();
                } else {
                    state.status = "queue unavailable".to_string();
                }
                state.clear_input();
                state.clear_slash_completion_selection();
                return;
            }
            if crate::text_is_potential_local_secret(&text) {
                if state.pending_secret_send.as_deref() != Some(text.as_str()) {
                    state.pending_secret_send = Some(text.clone());
                    state.queue(Line_::Warn(
                        "input looks like it contains a credential and was NOT sent. If a command is waiting for auth, cancel and let Dext open its masked local prompt instead — anything typed here goes into the model transcript. Press Enter again to send anyway.".to_string(),
                    ));
                    state.status =
                        "secret-looking input withheld · Enter again to send".to_string();
                    return;
                }
                state.pending_secret_send = None;
            } else {
                state.pending_secret_send = None;
            }
            state.queue(Line_::TurnSep);
            state.queue(Line_::User(text.clone()));
            if state.history.back().map(|s| s.as_str()) != Some(text.as_str()) {
                if state.history.len() >= INPUT_HISTORY_MAX {
                    state.history.pop_front();
                }
                state.history.push_back(text.clone());
            }
            state.history_idx = None;
            state.clear_input();
            state.clear_slash_completion_selection();
            // The agent task also honors /quit and /exit, but it cannot reach
            // back into TUI state, so quit must be mirrored here or the render
            // loop keeps running after the agent loop breaks.
            let quit_requested = matches!(text.trim(), "/quit" | "/exit");
            let _ = agent_input.send(FromTui::Submit {
                text,
                pane_width: state.transcript_area.width,
            });
            if quit_requested {
                state.quit = true;
            }
        }
        (KeyCode::PageUp | KeyCode::PageDown, _) => {}
        (KeyCode::Up | KeyCode::Down, m) if m.contains(KeyModifiers::SHIFT) => {}
        (KeyCode::Char('a'), m) if is_ctrl(m) => {
            state.cursor = composer::line_start(&state.input, state.cursor);
        }
        (KeyCode::Char(key @ ('u' | 'k' | 'w')), m) if is_ctrl(m) => {
            let cursor = state.cursor;
            let range = match key {
                'u' => composer::line_start(&state.input, cursor)..cursor,
                'k' => cursor..composer::line_end(&state.input, cursor),
                _ => composer::previous_word(&state.input, cursor)..cursor,
            };
            state.cursor = range.start;
            state.remove_input_range(range.start, range.end);
            state.reset_slash_completion_selection();
        }
        (KeyCode::Home, m) if !m.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
            state.cursor = composer::line_start(&state.input, state.cursor);
        }
        (KeyCode::End, m) if !m.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) => {
            state.cursor = composer::line_end(&state.input, state.cursor);
        }
        (KeyCode::Backspace, _) => {
            if state.cursor > 0 {
                let prev = state.input[..state.cursor]
                    .chars()
                    .last()
                    .map(|c| c.len_utf8())
                    .unwrap_or(0);
                let start = state.cursor - prev;
                state.remove_input_range(start, state.cursor);
                state.cursor = start;
                state.reset_slash_completion_selection();
            }
        }
        (KeyCode::Delete, _) => {
            if state.cursor < state.input.len() {
                let next = state.input[state.cursor..]
                    .chars()
                    .next()
                    .map(|c| c.len_utf8())
                    .unwrap_or(0);
                state.remove_input_range(state.cursor, state.cursor + next);
                state.reset_slash_completion_selection();
            }
        }
        (KeyCode::Left, _) => {
            if state.cursor > 0 {
                let prev = state.input[..state.cursor]
                    .chars()
                    .last()
                    .map(|c| c.len_utf8())
                    .unwrap_or(0);
                state.cursor -= prev;
            }
        }
        (KeyCode::Right, _) => {
            if state.cursor < state.input.len() {
                let next = state.input[state.cursor..]
                    .chars()
                    .next()
                    .map(|c| c.len_utf8())
                    .unwrap_or(0);
                state.cursor += next;
            }
        }
        (KeyCode::Up, m)
            if !m.contains(KeyModifiers::SHIFT) && state.input.trim_start().starts_with('/') =>
        {
            if state.move_slash_completion_selection(-1) {
                state.history_idx = None;
            }
        }
        (KeyCode::Down, m)
            if !m.contains(KeyModifiers::SHIFT) && state.input.trim_start().starts_with('/') =>
        {
            if state.move_slash_completion_selection(1) {
                state.history_idx = None;
            }
        }
        (key @ (KeyCode::Up | KeyCode::Down), m)
            if !m.intersects(
                KeyModifiers::CONTROL
                    | KeyModifiers::ALT
                    | KeyModifiers::SUPER
                    | KeyModifiers::META,
            ) && state.input_display_override.is_none()
                && let Some(target) = composer::vertical_cursor(
                    &state.input,
                    state.cursor,
                    state.input_area.width.saturating_sub(2).max(1) as usize,
                    key == KeyCode::Down,
                ) =>
        {
            state.cursor = target;
        }
        (KeyCode::Up, _) => {
            if state.input_display_override.is_some()
                || state.input.contains('\n')
                || state.history.is_empty()
            {
                return;
            }
            let idx = match state.history_idx {
                None => state.history.len().saturating_sub(1),
                Some(i) => i.saturating_sub(1),
            };
            if let Some(prev) = state.history.get(idx) {
                state.replace_input(prev.clone());
                state.history_idx = Some(idx);
                state.reset_slash_completion_selection();
            }
        }
        (KeyCode::Down, _) => {
            if state.input_display_override.is_some() || state.input.contains('\n') {
                return;
            }
            let Some(i) = state.history_idx else {
                return;
            };
            if i + 1 < state.history.len() {
                state.replace_input(state.history[i + 1].clone());
                state.history_idx = Some(i + 1);
                state.reset_slash_completion_selection();
            } else {
                state.clear_input();
                state.history_idx = None;
                state.clear_slash_completion_selection();
            }
        }
        (KeyCode::Char(c), m)
            if !m.contains(KeyModifiers::CONTROL) && !m.contains(KeyModifiers::ALT) =>
        {
            if c == '@'
                && !m.intersects(KeyModifiers::SUPER | KeyModifiers::META)
                && !state.input.trim_start().starts_with('/')
                && state.input[..state.cursor]
                    .chars()
                    .next_back()
                    .is_none_or(char::is_whitespace)
            {
                start_path_picker(state);
                return;
            }
            state.insert_input_char(c);
            if !state.move_composer_to_login_input_if_secret() {
                state.refresh_input_display_override();
                state.reset_slash_completion_selection();
            }
        }
        _ => {}
    }
}

#[cfg(unix)]
const KEYBOARD_ENHANCEMENT_ENV: &str = "DEXT_KEYBOARD_ENHANCEMENT";

#[cfg(unix)]
fn parse_bool_env(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" | "force" => Some(true),
        "" | "0" | "false" | "no" | "off" | "disabled" => Some(false),
        _ => None,
    }
}

#[cfg(unix)]
fn terminal_identity_supports_keyboard_enhancement(
    term: &str,
    term_program: &str,
    multiplexed: bool,
) -> bool {
    let term = term.to_ascii_lowercase();
    if multiplexed || term.starts_with("screen") || term.starts_with("tmux") {
        return false;
    }
    // Do not assume support from inherited marker variables or partial names.
    ["kitty", "wezterm", "alacritty", "foot", "ghostty", "rio"]
        .iter()
        .any(|name| {
            term_program.eq_ignore_ascii_case(name)
                || term == *name
                || term.strip_prefix("xterm-") == Some(*name)
                || term
                    .strip_prefix(name)
                    .is_some_and(|suffix| suffix == "-direct")
        })
}

#[cfg(unix)]
fn terminal_supports_keyboard_enhancement() -> bool {
    if let Ok(raw) = std::env::var(KEYBOARD_ENHANCEMENT_ENV)
        && let Some(on) = parse_bool_env(&raw)
    {
        return on;
    }
    // Unknown terminals use legacy keys; no query on the first-paint path.
    terminal_identity_supports_keyboard_enhancement(
        &std::env::var("TERM").unwrap_or_default(),
        &std::env::var("TERM_PROGRAM").unwrap_or_default(),
        std::env::var_os("TMUX").is_some() || std::env::var_os("STY").is_some(),
    )
}

#[cfg(not(unix))]
fn terminal_supports_keyboard_enhancement() -> bool {
    false
}

struct OwnedTerminal<B: Backend> {
    terminal: Terminal<ReplayBackend<B>>,
    clear_inline_viewport: bool,
}

impl<B: Backend> OwnedTerminal<B> {
    fn inline(terminal: Terminal<ReplayBackend<B>>) -> Self {
        Self {
            terminal,
            clear_inline_viewport: true,
        }
    }

    fn alternate(terminal: Terminal<ReplayBackend<B>>) -> Self {
        Self {
            terminal,
            clear_inline_viewport: false,
        }
    }
}

impl<B: Backend> std::ops::Deref for OwnedTerminal<B> {
    type Target = Terminal<ReplayBackend<B>>;

    fn deref(&self) -> &Self::Target {
        &self.terminal
    }
}

impl<B: Backend> std::ops::DerefMut for OwnedTerminal<B> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.terminal
    }
}

impl<B: Backend> Drop for OwnedTerminal<B> {
    fn drop(&mut self) {
        // Ratatui otherwise prints to stderr if showing the cursor fails in
        // Drop. Keep terminal restoration with our guards.
        self.terminal.backend_mut().tearing_down = true;
        if self.clear_inline_viewport {
            let origin = self.terminal.get_frame().area().as_position();
            let backend = self.terminal.backend_mut();
            // Unlike Terminal::clear, this doesn't save or query the cursor.
            // Leave it at the top of the former composer for the exit notice.
            if backend.size().is_ok_and(|size| origin.y < size.height)
                && backend.set_cursor_position(origin).is_ok()
            {
                let _ = backend.clear_region(ratatui::backend::ClearType::AfterCursor);
            }
        }
    }
}

struct AlternateScreenGuard;

impl AlternateScreenGuard {
    fn new() -> io::Result<Self> {
        let mut out = io::stdout();
        crate::session::mark_tui_alternate_screen();
        let guard = Self;
        crossterm::queue!(out, EnterAlternateScreen)?;
        if let Err(err) =
            crossterm::execute!(out, crossterm::cursor::Hide).and_then(|_| out.flush())
        {
            drop(guard);
            return Err(err);
        }
        Ok(guard)
    }
}

impl Drop for AlternateScreenGuard {
    fn drop(&mut self) {
        crate::session::leave_tui_alternate_screen();
    }
}

#[cfg(windows)]
struct WindowsInputMode {
    console: std::fs::File,
    original: u32,
}

#[cfg(windows)]
impl WindowsInputMode {
    fn capture() -> io::Result<Self> {
        use std::os::windows::{fs::OpenOptionsExt as _, io::AsRawHandle as _};
        use windows_sys::Win32::{
            Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE},
            System::Console::GetConsoleMode,
        };

        // Match Crossterm's CONIN$ even when standard input was redirected.
        let console = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(r"\\.\CONIN$")?;
        let mut original = 0;
        if unsafe { GetConsoleMode(console.as_raw_handle(), &mut original) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { console, original })
    }

    fn set(&self, mode: u32) -> io::Result<()> {
        use std::os::windows::io::AsRawHandle as _;
        use windows_sys::Win32::System::Console::SetConsoleMode;

        if unsafe { SetConsoleMode(self.console.as_raw_handle(), mode) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

struct TerminalGuard {
    #[cfg(windows)]
    windows_input: WindowsInputMode,
}

impl TerminalGuard {
    fn new() -> io::Result<Self> {
        Self::with_output(&mut io::stdout())
    }

    fn with_output(out: &mut impl Write) -> io::Result<Self> {
        #[cfg(windows)]
        let windows_input = {
            use windows_sys::Win32::System::Console::{
                ENABLE_ECHO_INPUT, ENABLE_LINE_INPUT, ENABLE_PROCESSED_INPUT,
            };
            let mode = WindowsInputMode::capture()?;
            let cooked = ENABLE_ECHO_INPUT | ENABLE_LINE_INPUT | ENABLE_PROCESSED_INPUT;
            mode.set(mode.original & !cooked)?;
            mode
        };
        #[cfg(not(windows))]
        crossterm::terminal::enable_raw_mode()?;
        crate::session::mark_tui_active();
        let guard = Self {
            #[cfg(windows)]
            windows_input,
        };
        let keyboard_enhancement_enabled = terminal_supports_keyboard_enhancement();
        let keyboard_flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;

        crossterm::queue!(out, EnableBracketedPaste)?;
        if keyboard_enhancement_enabled {
            crossterm::queue!(out, PushKeyboardEnhancementFlags(keyboard_flags))?;
            crate::session::mark_tui_keyboard_enhanced();
        }
        crossterm::execute!(
            out,
            crossterm::cursor::SetCursorStyle::SteadyBlock,
            crossterm::cursor::Show
        )?;

        out.flush()?;
        Ok(guard)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        // Crossterm's Windows disable_raw_mode enables three flags rather
        // than restoring the previous console input mode.
        #[cfg(windows)]
        if self.windows_input.set(self.windows_input.original).is_err() {
            let _ = crossterm::terminal::disable_raw_mode();
        }
        #[cfg(not(windows))]
        let _ = crossterm::terminal::disable_raw_mode();
        crate::session::restore_tui_modes();
    }
}

struct BackendViewerIo<'a> {
    agent_input: &'a tokio::sync::mpsc::UnboundedSender<FromTui>,
    runtime_control_input: &'a tokio::sync::mpsc::UnboundedSender<String>,
    steering_input: &'a tokio::sync::mpsc::UnboundedSender<String>,
    interrupt: &'a Arc<std::sync::atomic::AtomicBool>,
}

fn terminal_input_event(event: Option<io::Result<Event>>) -> Result<Event> {
    use anyhow::Context as _;

    event
        .unwrap_or_else(|| Err(io::ErrorKind::UnexpectedEof.into()))
        .context("reading terminal input")
}

async fn run_backend_viewer(
    state: &mut TuiState,
    ev_rx: &mut tokio::sync::mpsc::UnboundedReceiver<ToTui>,
    key_rx: &mut tokio::sync::mpsc::UnboundedReceiver<io::Result<Event>>,
    channels: BackendViewerIo<'_>,
) -> Result<()> {
    let _guard = AlternateScreenGuard::new()?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = OwnedTerminal::alternate(Terminal::new(ReplayBackend::new(backend))?);
    terminal.clear()?;
    let tick = Duration::from_millis(80);
    let mut last_tick = Instant::now();
    let mut burst = StreamBurst::default();
    let mut draw_next = true;

    while state.backend_viewer_open && !state.quit {
        if draw_next && terminal_has_render_area(&terminal)? {
            terminal.draw(|f| render_backend_viewer(f, state))?;
            state.frame_count = state.frame_count.wrapping_add(1);
        }
        let timeout = tick
            .checked_sub(last_tick.elapsed())
            .unwrap_or(Duration::ZERO);

        let stream_deadline = burst.deadline;
        draw_next = true;
        tokio::select! {
            key = key_rx.recv() => {
                let ev = terminal_input_event(key)?;
                match ev {
                    Event::Key(k) => handle_key(
                        state,
                        k,
                        channels.agent_input,
                        channels.runtime_control_input,
                        channels.steering_input,
                        channels.interrupt,
                    ),
                    Event::Mouse(mouse) => handle_mouse(state, mouse),
                    Event::Paste(pasted) => handle_paste(state, pasted),
                    _ => {}
                }
            }
            _ = tokio::time::sleep_until(stream_deadline.unwrap_or_else(tokio::time::Instant::now)), if stream_deadline.is_some() => {
                burst.flush(state);
            }
            _ = tokio::time::sleep(timeout), if state.agent_busy || state.compacting => {
                last_tick = Instant::now();
            }
            maybe_ev = ev_rx.recv() => {
                let Some(msg) = maybe_ev else {
                    state.quit = true;
                    break;
                };
                draw_next = burst.receive(state, msg, tokio::time::Instant::now());
            }
        }
    }

    burst.flush(state);
    Ok(())
}

#[cfg(unix)]
fn tui_shutdown_signal() -> io::Result<impl Future<Output = (&'static str, i32)>> {
    use tokio::signal::unix::{SignalKind, signal};
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut hangup = signal(SignalKind::hangup())?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => ("SIGINT", 128 + libc::SIGINT),
            _ = terminate.recv() => ("SIGTERM", 128 + libc::SIGTERM),
            _ = hangup.recv() => ("SIGHUP", 128 + libc::SIGHUP),
        }
    })
}

#[cfg(windows)]
fn tui_shutdown_signal() -> io::Result<impl Future<Output = (&'static str, i32)>> {
    let mut interrupt = tokio::signal::windows::ctrl_c()?;
    let mut ctrl_break = tokio::signal::windows::ctrl_break()?;
    Ok(async move {
        tokio::select! {
            _ = interrupt.recv() => ("Ctrl+C signal", 130),
            _ = ctrl_break.recv() => ("Ctrl+Break", 131),
        }
    })
}

#[cfg(not(any(unix, windows)))]
fn tui_shutdown_signal() -> io::Result<impl Future<Output = (&'static str, i32)>> {
    Ok(std::future::pending())
}

#[derive(Debug)]
pub(crate) struct TerminalExit(pub(crate) i32);

impl std::fmt::Display for TerminalExit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "terminal session ended with status {}", self.0)
    }
}

impl std::error::Error for TerminalExit {}

async fn run_terminal_owner(render: impl Future<Output = Result<()>>) -> TerminalExit {
    enum Exit {
        Rendered(Result<()>),
        Panic(Option<crate::CrashSnapshot>),
        Signal(&'static str, i32),
    }

    let (signal, mut crashes) = match tui_shutdown_signal()
        .map_err(anyhow::Error::from)
        .and_then(|signal| Ok((signal, crate::route_tui_crashes()?)))
    {
        Ok(routes) => routes,
        Err(error) => {
            let _ = writeln!(
                io::stderr(),
                "Dext could not set up TUI shutdown handling: {error}"
            );
            return TerminalExit(1);
        }
    };
    let outcome = std::panic::AssertUnwindSafe(async {
        tokio::select! {
            biased;
            snapshot = crashes.recv() => Exit::Panic(snapshot.flatten()),
            (name, code) = signal => Exit::Signal(name, code),
            result = render => Exit::Rendered(result),
        }
    })
    .catch_unwind()
    .await;

    crashes.close();
    // The renderer and its terminal guards have been dropped. Never print
    // diagnostics at the live cursor or attempt to resume a panicked agent.
    let snapshot = match (outcome, crashes.try_recv()) {
        (Ok(Exit::Panic(snapshot)), _) => snapshot,
        (Err(payload), queued) => {
            // A panic_any payload can panic again in Drop. This process is
            // already exiting; keep it from interrupting crash reporting.
            std::mem::forget(payload);
            queued.ok().flatten()
        }
        (_, Ok(snapshot)) => snapshot,
        (Ok(Exit::Rendered(Ok(()))), _) => return TerminalExit(0),
        (Ok(Exit::Rendered(Err(error))), _) => {
            let detail = single_line_display_text(&format!("{error:#}"));
            let _ = writeln!(io::stderr(), "Dext terminal session ended: {detail}");
            return TerminalExit(1);
        }
        (Ok(Exit::Signal(name, code)), _) => {
            let _ = writeln!(io::stderr(), "Dext stopped after {name}.");
            return TerminalExit(code);
        }
    };
    let _ = writeln!(
        io::stderr(),
        "Dext stopped after an internal panic. Restart Dext to continue."
    );
    if let Some(snapshot) = snapshot
        && let Some(id) = persist_tui_snapshot(move || snapshot.persist()).await
    {
        let _ = writeln!(io::stderr(), "{}", crate::crash_snapshot_notice(&id));
    }
    TerminalExit(101)
}

async fn persist_tui_snapshot(
    write: impl FnOnce() -> Option<String> + Send + 'static,
) -> Option<String> {
    // A slow state directory must not indefinitely delay exit after restore.
    let mut task = tokio::task::spawn_blocking(write);
    match tokio::time::timeout(Duration::from_millis(500), &mut task).await {
        Ok(result) => result.ok().flatten(),
        Err(_) => {
            // In-flight filesystem I/O cannot be cancelled; don't start a queued write.
            task.abort();
            None
        }
    }
}

struct TuiTasks {
    agent: tokio::task::JoinHandle<()>,
    bridge: tokio::task::JoinHandle<()>,
    interrupt: Arc<std::sync::atomic::AtomicBool>,
}

impl Drop for TuiTasks {
    fn drop(&mut self) {
        crate::provider::interrupt_active_oauth_login();
        self.interrupt.store(true, Ordering::SeqCst);
        self.agent.abort();
        self.bridge.abort();
    }
}

pub(crate) async fn run(agent: Agent, initial_task: Option<String>) -> TerminalExit {
    run_terminal_owner(render_session(agent, initial_task)).await
}

async fn render_session(mut agent: Agent, initial_task: Option<String>) -> Result<()> {
    let model = agent.model.clone();
    let context_window_tokens = agent.context_window_tokens();
    let sandbox = agent.sandbox_root.display().to_string();
    let approval_profile = agent.approval_profile();
    let thinking_effort = agent.thinking_effort();
    let reasoning_mode = agent.reasoning_mode();
    let context_mode = agent.context_mode;
    let session_index = welcome_session_index(
        &agent.sandbox_root,
        &agent.session_id,
        agent.session_enabled,
    );
    let initial_todos = initial_todo_items(&agent.sandbox_root, &agent.session_id);
    let auto_approved_count = agent.auto_approved_privileged_tool_count();
    let (ev_tx, mut ev_rx) = tokio::sync::mpsc::unbounded_channel::<ToTui>();
    let warning_tx = ev_tx.clone();
    let warning_guard = crate::events::route_runtime_warnings(move |message| {
        let event = AgentEvent::Warn(message);
        crate::record_crash_event(&event);
        // A closed UI must not fall back to stderr while raw mode is active.
        let _ = warning_tx.send(ToTui::Event(event));
    });
    let _guard = TerminalGuard::new()?;
    let stdout = io::stdout();
    let backend = ReplayBackend::new(CrosstermBackend::new(stdout));
    let mut terminal = OwnedTerminal::inline(Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Inline(VIEWPORT_HEIGHT),
        },
    )?);

    let (in_tx, mut in_rx) = tokio::sync::mpsc::unbounded_channel::<FromTui>();
    let (key_tx, mut key_rx) = tokio::sync::mpsc::unbounded_channel::<io::Result<Event>>();
    let git_probe_root = agent.sandbox_root.clone();
    let probe_root = git_probe_root.clone();
    let mut git_probe = tokio::task::spawn_blocking(move || tui_git_summary(&probe_root));
    let (git_context, git_probe_pending) =
        match tokio::time::timeout(Duration::from_millis(8), &mut git_probe).await {
            Ok(Ok(summary)) => (summary, false),
            Ok(Err(_)) => (None, false),
            Err(_) => {
                let ui_tx = ev_tx.clone();
                let agent_tx = in_tx.clone();
                tokio::spawn(async move {
                    if let Ok(summary) = git_probe.await {
                        let _ = ui_tx.send(ToTui::GitSummary {
                            root: git_probe_root.clone(),
                            epoch: 0,
                            summary: summary.clone(),
                        });
                        let _ = agent_tx.send(FromTui::GitContext {
                            root: git_probe_root,
                            epoch: 0,
                            summary,
                        });
                    }
                });
                (None, true)
            }
        };

    let interrupt = agent.interrupt.clone();
    agent.set_sink(Box::new(TuiSink {
        tx: ev_tx.clone(),
        live_slots: Arc::new(tokio::sync::Semaphore::new(LIVE_OUTPUT_QUEUE_CAP)),
    }));
    agent.pretty = false;
    agent.silent = false;

    // Keyboard reader thread — store handle so we can signal shutdown
    let (key_kill_tx, key_kill_rx) = std::sync::mpsc::channel::<()>();
    let key_handle = std::thread::spawn(move || {
        loop {
            if !matches!(
                key_kill_rx.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ) {
                break;
            }
            match cterm_event::poll(Duration::from_millis(80)) {
                Ok(false) => continue,
                Ok(true) => {}
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let _ = key_tx.send(Err(error));
                    break;
                }
            }
            match cterm_event::read() {
                Ok(ev) => {
                    if key_tx.send(Ok(ev)).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let _ = key_tx.send(Err(error));
                    break;
                }
            }
        }
    });

    let mut state = TuiState::new(
        model,
        context_window_tokens,
        sandbox,
        approval_profile,
        thinking_effort,
    );
    state.context_mode = context_mode;
    state.reasoning_mode = reasoning_mode;
    state.provider_label = agent.provider_id.clone();
    state.api_family = crate::api_family_label(agent.request_contract()).to_string();
    state.auth_source = agent.key_source.clone();
    state.sandbox_path = agent.sandbox_root.clone();
    agent.git_context = git_context.clone();
    state.git_branch = git_context.clone();
    state.git_refresh_in_flight = git_probe_pending;
    if !git_probe_pending {
        state.git_branch_refreshed = Some(Instant::now());
    }
    state.set_todo_items(initial_todos);
    let banner = welcome_banner(
        &state.sandbox,
        &state.model,
        state.thinking_effort,
        state.approval_profile,
        auto_approved_count,
        git_context.as_deref(),
        session_index,
    );
    queue_welcome_banner(&mut state, banner);
    if let Some(task) = initial_task {
        state.queue(Line_::User(task.clone()));
        let _ = in_tx.send(FromTui::Submit {
            text: task,
            pane_width: 0,
        });
    }

    // Move agent into a task; communicate via channels
    let (cmd_tx, mut cmd_rx) = tokio::sync::mpsc::unbounded_channel::<FromTui>();
    let (runtime_control_tx, runtime_control_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let direct_runtime_control_tx = runtime_control_tx.clone();
    let (steer_tx, steer_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
    let direct_steer_tx = steer_tx.clone();
    agent.install_runtime_controls(runtime_control_rx, runtime_control_tx.clone());
    agent.install_steering(steer_rx, steer_tx);
    let picker_tx = ev_tx.clone();
    let handle = tokio::spawn(async move {
        let mut git_epoch = 0u64;
        let mut picker_root = agent.sandbox_root.clone();
        loop {
            let received = tokio::select! {
                command = cmd_rx.recv() => command,
                _ = agent.background_wakeup() => {
                    agent.service_background(false).await;
                    agent.checkpoint_latest_session("outer_loop_autosave");
                    continue;
                }
            };
            let Some(cmd) = received else {
                break;
            };
            match cmd {
                FromTui::Submit { text, pane_width } => {
                    agent.slash_render_width = (pane_width > 0).then_some(usize::from(pane_width));
                    if crate::is_slash_command(&text) {
                        let trimmed = text.trim();
                        if let Some(parsed) = parse_compact_slash(trimmed) {
                            match parsed {
                                Ok(crate::CompactSlash::RunNow) => {
                                    agent.interrupt.store(false, Ordering::SeqCst);
                                    let _ = agent.compact().await;
                                }
                                Ok(crate::CompactSlash::Status) => {
                                    let current = agent.compact_threshold_chars();
                                    let base = history_char_budget_with_window(
                                        agent.context_window_tokens(),
                                        None,
                                        agent.context_mode,
                                        HISTORY_CHAR_BUDGET_END_TURN_PERCENT,
                                    );
                                    match agent.compact_threshold_override_percent() {
                                        Some(percent) => agent.sink.emit(AgentEvent::Slash(format!(
                                            "compact threshold: {current} chars ({percent}% of model context window; auto baseline {base})"
                                        ))),
                                        None => agent.sink.emit(AgentEvent::Slash(format!(
                                            "compact threshold: {current} chars (auto: {} mode)",
                                            agent.context_mode.as_str()
                                        ))),
                                    }
                                    agent.sink.emit(AgentEvent::Slash(
                                        agent.background_compaction_status(),
                                    ));
                                }
                                Ok(crate::CompactSlash::Auto) => {
                                    agent.set_compact_threshold_auto();
                                    agent.sink.emit(AgentEvent::Slash(format!(
                                        "compact threshold reset to auto {} ({})",
                                        agent.context_mode.as_str(),
                                        agent.compact_threshold_chars()
                                    )));
                                }
                                Ok(crate::CompactSlash::SetPercent(percent)) => {
                                    let chars = agent.set_compact_threshold_percent(percent);
                                    agent.sink.emit(AgentEvent::Slash(format!(
                                        "compact threshold set to {percent}% -> {chars} chars"
                                    )));
                                }
                                Ok(crate::CompactSlash::Background(choice)) => {
                                    match agent.configure_background_compaction(choice).await {
                                        Ok(message) => agent.sink.emit(AgentEvent::Slash(message)),
                                        Err(error) => agent.sink.emit(AgentEvent::Error(format!(
                                            "[background compaction] {error:#}"
                                        ))),
                                    }
                                }
                                Err(msg) => agent.sink.emit(AgentEvent::Slash(msg.to_string())),
                            }
                        } else if trimmed == "/pack"
                            || trimmed.starts_with("/pack ")
                            || trimmed == "/packs"
                            || trimmed.starts_with("/packs ")
                        {
                            let raw = trimmed
                                .trim_start_matches("/packs")
                                .trim_start_matches("/pack")
                                .trim();
                            if let Some((selector, task)) = packs::pack_invocation_args(raw) {
                                if let Err(e) = agent.run_pack(selector, task).await {
                                    agent
                                        .sink
                                        .emit(AgentEvent::Error(format!("[pack error] {e:#}")));
                                }
                            } else if !run_slash(&text, &mut agent) {
                                break;
                            }
                        } else if !run_slash(&text, &mut agent) {
                            break;
                        }
                    } else {
                        match agent.try_consume_pending_login_input(&text) {
                            Ok(Some(msg)) => agent.sink.emit(AgentEvent::Slash(msg)),
                            Ok(None) => {
                                if let Err(e) = agent.chat(text).await {
                                    agent.sink.emit(AgentEvent::Error(format!("[error] {e:#}")));
                                }
                            }
                            Err(e) => {
                                agent
                                    .sink
                                    .emit(AgentEvent::Error(format!("[login error] {e:#}")));
                            }
                        }
                    }
                    if agent.sandbox_root != picker_root {
                        picker_root = agent.sandbox_root.clone();
                        git_epoch = git_epoch.wrapping_add(1);
                        let _ = picker_tx.send(ToTui::RootChanged(picker_root.clone()));
                    }
                    agent.interrupt.store(false, Ordering::SeqCst);
                    agent.checkpoint_latest_session("outer_loop_autosave");
                }
                FromTui::LoginInput(mut text) => {
                    let result = if text.trim_start().starts_with("/login") {
                        if run_slash(&text, &mut agent) {
                            Ok(None)
                        } else {
                            break;
                        }
                    } else {
                        agent.try_consume_pending_login_input(&text)
                    };
                    clear_secret_string(&mut text);
                    match result {
                        Ok(Some(msg)) => {
                            agent.emit_runtime_provider_state();
                            agent.sink.emit(AgentEvent::Slash(msg));
                        }
                        Ok(None) => {
                            agent.emit_runtime_provider_state();
                            agent.sink.emit(AgentEvent::LoginInputMode {
                                provider: agent.pending_login_provider.clone(),
                            });
                        }
                        Err(e) => {
                            agent
                                .sink
                                .emit(AgentEvent::Error(format!("[login error] {e:#}")));
                            agent.sink.emit(AgentEvent::LoginInputMode {
                                provider: agent.pending_login_provider.clone(),
                            });
                        }
                    }
                    agent.interrupt.store(false, Ordering::SeqCst);
                    agent.checkpoint_latest_session("outer_loop_autosave");
                }
                FromTui::LoginCancel => {
                    let cancelled_oauth = crate::cancel_pending_oauth_login();
                    let message = if let Some(provider) = agent.clear_pending_login() {
                        format!("cancelled pending login for {provider}")
                    } else if cancelled_oauth {
                        "cancelled pending OAuth login".to_string()
                    } else {
                        "no login is waiting for credentials".to_string()
                    };
                    agent.sink.emit(AgentEvent::Slash(message));
                }
                FromTui::CycleEffort(step) => {
                    let effort = agent.cycle_thinking_effort(step);
                    agent
                        .sink
                        .emit(AgentEvent::ThinkingEffortChanged { effort });
                    agent.sink.emit(AgentEvent::Slash(format!(
                        "thinking effort -> {} (model reasoning depth/tool persistence)",
                        effort.as_str()
                    )));
                }
                FromTui::GitContext {
                    root,
                    epoch,
                    summary,
                } => {
                    if root == agent.sandbox_root && epoch == git_epoch {
                        agent.git_context = summary;
                    }
                }
                FromTui::ResumeChoices(request_id, cancelled) => {
                    let root = agent.sandbox_root.clone();
                    let seat = agent.seat.as_ref().map(|seat| seat.id.clone());
                    let ui_tx = picker_tx.clone();
                    tokio::task::spawn_blocking(move || {
                        let result = ResumeDiscovery::start(&root, seat, &cancelled)
                            .map(|scan| scan.next_page(&cancelled));
                        if !cancelled.load(Ordering::Relaxed) {
                            let _ = ui_tx.send(ToTui::ResumeChoices { request_id, result });
                        }
                    });
                }
                FromTui::ResumeMore(request_id, discovery, cancelled) => {
                    let ui_tx = picker_tx.clone();
                    tokio::task::spawn_blocking(move || {
                        let result = Ok(discovery.next_page(&cancelled));
                        if !cancelled.load(Ordering::Relaxed) {
                            let _ = ui_tx.send(ToTui::ResumeChoices { request_id, result });
                        }
                    });
                }
                FromTui::ResumeSelected(path) => {
                    let seat = agent.seat.as_ref().map(|seat| seat.id.clone());
                    match agent.load_session_from_path_for_seat(&path, seat.as_deref()) {
                        Ok(loaded) => {
                            git_epoch = git_epoch.wrapping_add(1);
                            picker_root = agent.sandbox_root.clone();
                            agent.sink.emit(AgentEvent::Slash(format!(
                                "loaded {} messages from {}",
                                agent.history.len(),
                                loaded.display()
                            )));
                            let _ = picker_tx.send(ToTui::ResumeLoaded {
                                root: agent.sandbox_root.clone(),
                                git: agent.git_context.clone(),
                                todos: initial_todo_items(&agent.sandbox_root, &agent.session_id),
                            });
                            agent.sink.emit(AgentEvent::ThinkingEffortChanged {
                                effort: agent.thinking_effort(),
                            });
                            agent.sink.emit(AgentEvent::ReasoningModeChanged {
                                mode: agent.reasoning_mode(),
                            });
                            agent.sink.emit(AgentEvent::UsageUpdate {
                                turn: Usage::default(),
                                session: agent.session_usage,
                            });
                            agent.emit_runtime_provider_state();
                            agent.sink.emit(AgentEvent::HistoryContextUpdated {
                                chars: agent.history_chars(),
                                tokens: Some(agent.estimated_context_tokens_from_history()),
                            });
                        }
                        Err(error) => {
                            let _ = picker_tx.send(ToTui::ResumeLoadFailed(format!("{error:#}")));
                        }
                    }
                    agent.interrupt.store(false, Ordering::SeqCst);
                    agent.checkpoint_latest_session("outer_loop_autosave");
                }
                FromTui::Quit => break,
            }
        }
        agent.service_background(false).await;
        agent.settle_background("tui_shutdown").await;
        agent.checkpoint_latest_session("outer_loop_autosave");
    });

    // Bridge: relay in_rx → cmd_tx
    let bridge_cmd_tx = cmd_tx.clone();
    let bridge = tokio::spawn(async move {
        while let Some(c) = in_rx.recv().await {
            if bridge_cmd_tx.send(c).is_err() {
                break;
            }
        }
    });

    let mut tasks = TuiTasks {
        agent: handle,
        bridge,
        interrupt: interrupt.clone(),
    };
    let tick = Duration::from_millis(80);
    let mut last_tick = Instant::now();
    let mut burst = StreamBurst::default();
    let mut draw_next = true;
    let mut pending_input = None;

    while !state.quit {
        if let Some(picker) = state.path_picker.as_mut()
            && picker.loading
            && !picker.scan_started
        {
            picker.scan_started = true;
            let root = picker.root.clone();
            let directory = picker.directory.clone();
            let cancelled = picker.cancelled.clone();
            let request_id = picker.request_id;
            let tx = ev_tx.clone();
            tokio::task::spawn_blocking(move || {
                let (choices, truncated) = scan_paths(&root, &directory, &cancelled);
                if !cancelled.load(Ordering::Relaxed) {
                    let _ = tx.send(ToTui::PathChoices {
                        request_id,
                        root,
                        directory,
                        choices,
                        truncated,
                    });
                }
            });
        }
        if state.backend_viewer_open {
            burst.flush(&mut state);
            Backend::flush(terminal.backend_mut())?;
            run_backend_viewer(
                &mut state,
                &mut ev_rx,
                &mut key_rx,
                BackendViewerIo {
                    agent_input: &in_tx,
                    runtime_control_input: &direct_runtime_control_tx,
                    steering_input: &direct_steer_tx,
                    interrupt: &interrupt,
                },
            )
            .await?;
            draw_next = true;
            continue;
        }

        if state.begin_git_branch_refresh() {
            let root = state.sandbox_path.clone();
            let epoch = state.git_epoch;
            let tx = ev_tx.clone();
            tokio::task::spawn_blocking(move || {
                let summary = tui_git_summary(&root);
                let _ = tx.send(ToTui::GitSummary {
                    root,
                    epoch,
                    summary,
                });
            });
        }
        if draw_next && terminal_has_render_area(&terminal)? {
            let width = current_transcript_pane_width(&mut terminal, &state)?;
            state.set_answer_width(width);
            state.seal_answer_progress(false);
            if state.visual_transaction_pending && width > 0 {
                synchronized_update(&mut terminal, |terminal| {
                    if transcript_requires_rebuild(&state, width) {
                        purge_and_rebuild_transcript_inner(terminal, &mut state, width)?;
                    }
                    if !transcript_requires_rebuild(&state, width) {
                        flush_pending_insert(terminal, &mut state, width)?;
                    }
                    terminal.draw(|f| draw(f, &mut state))?;
                    Ok(())
                })?;
                state.visual_transaction_pending = false;
            } else {
                if transcript_requires_rebuild(&state, width) {
                    purge_and_rebuild_transcript(&mut terminal, &mut state, width)?;
                }
                if !transcript_requires_rebuild(&state, width) {
                    flush_pending_insert(&mut terminal, &mut state, width)?;
                }
                terminal.draw(|f| draw(f, &mut state))?;
            }
            state.frame_count = state.frame_count.wrapping_add(1);
        }
        let timeout = tick
            .checked_sub(last_tick.elapsed())
            .unwrap_or(Duration::ZERO);

        let git_refresh_in = state
            .git_branch_refreshed
            .map_or(Duration::from_secs(2), |at| {
                Duration::from_secs(2).saturating_sub(at.elapsed())
            });
        let stream_deadline = burst.deadline;
        draw_next = true;
        tokio::select! {
            key = async {
                match pending_input.take() {
                    Some(event) => Some(event),
                    None => key_rx.recv().await,
                }
            } => {
                let ev = terminal_input_event(key)?;
                if matches!(ev, Event::Resize(..)) {
                    // The redraw queries the current terminal size; intermediate sizes are obsolete.
                    for _ in 0..128 {
                        match key_rx.try_recv() {
                            Ok(Ok(Event::Resize(..))) => {}
                            Ok(next) => { pending_input = Some(next); break; }
                            Err(_) => break,
                        }
                    }
                }
                match ev {
                    Event::Key(k) => handle_key(
                        &mut state,
                        k,
                        &in_tx,
                        &direct_runtime_control_tx,
                        &direct_steer_tx,
                        &interrupt,
                    ),
                    Event::Mouse(mouse) => handle_mouse(&mut state, mouse),
                    Event::Paste(pasted) => handle_paste(&mut state, pasted),
                    _ => {}
                }
            }
            _ = tokio::time::sleep_until(stream_deadline.unwrap_or_else(tokio::time::Instant::now)), if stream_deadline.is_some() => {
                burst.flush(&mut state);
            }
            _ = tokio::time::sleep(timeout), if state.agent_busy || state.compacting => {
                last_tick = Instant::now();
            }
            _ = tokio::time::sleep(git_refresh_in), if !state.git_refresh_in_flight => {
                draw_next = false;
            }
            maybe_ev = ev_rx.recv() => {
                let Some(msg) = maybe_ev else { break };
                draw_next = burst.receive(&mut state, msg, tokio::time::Instant::now());
            }
        }
    }

    burst.flush(&mut state);
    crate::provider::interrupt_active_oauth_login();
    interrupt.store(true, Ordering::SeqCst);
    state.close_resume_picker();
    if let Some(pending) = state.pending_perm.take() {
        let _ = pending.responder.try_send(Choice::Deny);
    }
    cancel_local_auth_secret(&mut state);
    state.clear_login_input();

    // Stop forwarding input even if the startup Git probe still owns a sender.
    tasks.bridge.abort();
    drop(in_tx);
    let _ = cmd_tx.send(FromTui::Quit);
    drop(cmd_tx);

    let deadline = tokio::time::sleep(Duration::from_millis(800));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            biased;
            _ = &mut tasks.agent => break,
            _ = &mut deadline => {
                tasks.agent.abort();
                break;
            }
            Some(msg) = ev_rx.recv() => apply_tui_shutdown_message(&mut state, msg),
        }
    }

    // Stop producers before draining so noisy workers cannot extend shutdown.
    ev_rx.close();
    while let Ok(msg) = ev_rx.try_recv() {
        apply_tui_shutdown_message(&mut state, msg);
    }
    if terminal_has_render_area(&terminal)? {
        let width = current_transcript_pane_width(&mut terminal, &state)?;
        if transcript_requires_rebuild(&state, width) {
            purge_and_rebuild_transcript(&mut terminal, &mut state, width)?;
        }
        if !transcript_requires_rebuild(&state, width) {
            flush_pending_insert(&mut terminal, &mut state, width)?;
        }
        terminal.draw(|f| draw(f, &mut state))?;
    }

    drop(key_rx);
    let _ = key_kill_tx.send(());
    // The reader can sit inside a blocking console read that only returns on
    // further input (notably Windows ConPTY after quit, where no input records
    // ever arrive again), so never let process exit depend on an unbounded
    // join; detach the thread once the bounded wait elapses.
    let key_join_deadline = Instant::now() + Duration::from_millis(600);
    loop {
        if key_handle.is_finished() {
            let _ = key_handle.join();
            break;
        }
        if Instant::now() >= key_join_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    drop(terminal);
    drop(_guard);
    drop(warning_guard);
    Ok(())
}

fn run_slash(line: &str, agent: &mut Agent) -> bool {
    let trimmed = line.trim();
    if trimmed == "/quit" || trimmed == "/exit" {
        return false;
    }
    handle_slash(line, agent).unwrap_or(true)
}

#[cfg(test)]
pub(crate) fn steering_delivered_text_for_test(
    messages: usize,
    preview: &str,
    width: u16,
) -> Text<'static> {
    let item = Line_::SteeringDelivered {
        messages,
        preview: preview.to_string(),
    };
    line_to_text(&item, width)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::StoredCredential;
    use std::sync::atomic::AtomicBool;

    #[cfg(unix)]
    fn terminal_settings() -> libc::termios {
        #[cfg(target_os = "macos")]
        {
            // Darwin sets PENDIN on canonical-mode restoration; FIONREAD settles it.
            let mut pending: libc::c_int = -1;
            assert_eq!(
                unsafe { libc::ioctl(libc::STDIN_FILENO, libc::FIONREAD, &mut pending) },
                0
            );
            assert_eq!(pending, 0, "fixture input queue must remain empty");
        }
        let mut settings: libc::termios = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::tcgetattr(libc::STDIN_FILENO, &mut settings) },
            0
        );
        settings
    }

    #[cfg(unix)]
    fn assert_terminal_settings_restored(original: libc::termios) {
        let restored = terminal_settings();
        assert_eq!(restored.c_lflag, original.c_lflag);
        assert_eq!(restored.c_iflag, original.c_iflag);
        assert_eq!(restored.c_oflag, original.c_oflag);
        assert_eq!(restored.c_cflag, original.c_cflag);
        assert_eq!(restored.c_cc, original.c_cc);
    }

    #[test]
    fn composer_home_end_and_at_picker_preserve_draft() {
        let mut state = TuiState::new(
            "test".into(),
            1024,
            ".".into(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (submit, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (control, _) = tokio::sync::mpsc::unbounded_channel();
        let (steer, _) = tokio::sync::mpsc::unbounded_channel();
        let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let key = |state: &mut TuiState, key| {
            handle_key(
                state,
                KeyEvent::new(key, KeyModifiers::NONE),
                &submit,
                &control,
                &steer,
                &flag,
            )
        };
        state.replace_input("first\néclair ".into());
        key(&mut state, KeyCode::Home);
        assert_eq!(state.cursor, 6);
        key(&mut state, KeyCode::End);
        assert_eq!(state.cursor, state.input.len());
        key(&mut state, KeyCode::Char('@'));
        assert!(state.path_picker.is_some());
        key(&mut state, KeyCode::Esc);
        assert!(state.path_picker.is_none());
        assert_eq!(state.input, "first\néclair ");
        assert!(rx.try_recv().is_err());
    }

    #[cfg(unix)]
    #[test]
    fn terminal_owner_restores_before_reporting_failures() {
        use std::os::fd::{FromRawFd, OwnedFd};
        use std::os::unix::net::UnixStream;
        use std::os::unix::process::CommandExt as _;
        use std::process::{Command, Stdio};

        const CHILD: &str = "DEXT_TEST_TERMINAL_PANIC_CHILD";
        if let Ok(mode) = std::env::var(CHILD) {
            let original = terminal_settings();
            crate::install_panic_hook();
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let result = runtime.block_on(run_terminal_owner(async {
                let _terminal = TerminalGuard::new()?;
                let _alternate = AlternateScreenGuard::new()?;
                match mode.as_str() {
                    "renderer" => {
                        let mut terminal = OwnedTerminal::alternate(Terminal::with_options(
                            ReplayBackend::new(CrosstermBackend::new(io::stdout())),
                            TerminalOptions {
                                viewport: Viewport::Fixed(Rect::new(0, 0, 10, 10)),
                            },
                        )?);
                        terminal.hide_cursor()?;
                        struct Payload;
                        impl Drop for Payload {
                            fn drop(&mut self) {
                                panic!("private panic payload destructor");
                            }
                        }
                        synchronized_update(&mut terminal, |_| std::panic::panic_any(Payload))
                            .map_err(Into::into)
                    }
                    "io-error" => {
                        Err(io::Error::other("injected terminal\x1b[?1049h I/O error").into())
                    }
                    "input-error" => {
                        terminal_input_event(Some(Err(io::Error::from_raw_os_error(libc::EIO))))
                            .map(|_| ())
                    }
                    "quit" => {
                        let (ready, started) = tokio::sync::oneshot::channel();
                        tokio::task::spawn_blocking(move || {
                            let _ = ready.send(());
                            loop {
                                std::thread::park();
                            }
                        });
                        started.await?;
                        Ok(())
                    }
                    "worker" => {
                        let _worker = tokio::spawn(async {
                            panic!("private panic payload");
                        });
                        std::future::pending().await
                    }
                    _ => unreachable!(),
                }
            }));
            let code = match mode.as_str() {
                "io-error" | "input-error" => 1,
                "quit" => 0,
                _ => 101,
            };
            assert_eq!(result.0, code);
            assert_terminal_settings_restored(original);
            crate::exit_terminal_runtime(runtime, code);
        }

        for (mode, code) in [
            ("renderer", 101),
            ("worker", 101),
            ("io-error", 1),
            ("input-error", 1),
            ("quit", 0),
        ] {
            let home = crate::main_tests::temp_test_dir("terminal-panic-home");
            let _cleanup = crate::main_tests::RemoveDirOnDrop(home.clone());
            let (mut read, write) = UnixStream::pair().unwrap();
            let mut master = -1;
            let mut slave = -1;
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            let _master = unsafe { OwnedFd::from_raw_fd(master) };
            let slave = unsafe { OwnedFd::from_raw_fd(slave) };
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "tui::tests::terminal_owner_restores_before_reporting_failures",
                    "--nocapture",
                ])
                .env(CHILD, mode)
                .env("DEXT_HOME", &home)
                .env("DEXT_KEYBOARD_ENHANCEMENT", "1")
                .stdin(Stdio::from(slave))
                .stdout(Stdio::from(OwnedFd::from(write.try_clone().unwrap())))
                .stderr(Stdio::from(OwnedFd::from(write)));
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1
                        || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as libc::c_ulong, 0)
                            == -1
                    {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = command.spawn().unwrap();
            drop(command);
            let deadline = Instant::now() + Duration::from_secs(5);
            let status = loop {
                if let Some(status) = child.try_wait().unwrap() {
                    break status;
                }
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("terminal panic regression timed out for {mode}");
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            use std::io::Read as _;
            // Darwin does not support SO_RCVTIMEO on these local sockets. The
            // reaped child owned the only writer, so drain without blocking.
            read.set_nonblocking(true).unwrap();
            let mut output = String::new();
            read.read_to_string(&mut output).unwrap();
            assert_eq!(status.code(), Some(code), "{mode}: {output:?}");
            let after = |needle| {
                output
                    .find(needle)
                    .unwrap_or_else(|| panic!("missing {needle:?} in {mode}: {output:?}"))
            };
            if mode == "renderer" {
                assert!(after("\x1b[?2026h") < after("\x1b[?2026l"));
                assert!(after("\x1b[?2026l") < after("\x1b[?1049l"));
            }
            assert!(after("\x1b[?1049l") < after("\x1b[<1u"));
            assert!(after("\x1b[<1u") < after("\x1b[?2004l"));
            if code != 101 {
                if code == 1 {
                    let detail = if mode == "io-error" {
                        "injected terminal I/O error"
                    } else {
                        "reading terminal input"
                    };
                    assert!(
                        after("\x1b[?2004l")
                            < after(&format!("Dext terminal session ended: {detail}"))
                    );
                    assert_eq!(output.matches("\x1b[?1049h").count(), 1, "{output:?}");
                } else {
                    assert!(!output.contains("Dext terminal session ended"));
                }
                assert!(!home.join("crashes").exists());
                continue;
            }
            assert!(after("\x1b[?2004l") < after("Dext stopped after an internal panic"));
            assert!(output.contains("[dext crash snapshot id: crash-"));
            assert!(!output.contains("private panic payload"), "{output:?}");
            let mut snapshots = std::fs::read_dir(home.join("crashes")).unwrap();
            let snapshot = snapshots.next().unwrap().unwrap();
            assert!(snapshots.next().is_none());
            let body = std::fs::read_to_string(snapshot.path()).unwrap();
            assert!(!body.contains("private panic payload"));
            let json: Value = serde_json::from_str(&body).unwrap();
            assert!(output.contains(json["id"].as_str().unwrap()));
            assert_eq!(
                json["location"]["file_sha256"],
                crate::sha256_hex_str(file!())
            );
        }
    }

    #[tokio::test]
    async fn stuck_snapshot_writer_does_not_delay_terminal_owner_exit() {
        let (started, running) = tokio::sync::oneshot::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let writer = persist_tui_snapshot(move || {
            let _ = started.send(());
            let _ = held.recv();
            Some("late snapshot".into())
        });
        let (result, running) = tokio::join!(
            tokio::time::timeout(Duration::from_secs(3), writer),
            running,
        );
        drop(release);
        running.expect("snapshot writer started");
        assert_eq!(result.expect("snapshot wait must be bounded"), None);
    }

    #[cfg(unix)]
    #[test]
    fn terminal_setup_errors_restore_raw_mode() {
        use std::os::fd::FromRawFd;
        use std::os::unix::process::CommandExt as _;
        use std::process::{Command, Stdio};

        const CHILD_ENV: &str = "DEXT_TEST_TERMINAL_SETUP_CHILD";
        if std::env::var_os(CHILD_ENV).is_none() {
            let mut master = -1;
            let mut slave = -1;
            assert_eq!(
                unsafe {
                    libc::openpty(
                        &mut master,
                        &mut slave,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            let _master = unsafe { std::fs::File::from_raw_fd(master) };
            let slave = unsafe { std::fs::File::from_raw_fd(slave) };
            let mut command = Command::new(std::env::current_exe().unwrap());
            command
                .args([
                    "--exact",
                    "tui::tests::terminal_setup_errors_restore_raw_mode",
                    "--nocapture",
                ])
                .env(CHILD_ENV, "1")
                .env("DEXT_KEYBOARD_ENHANCEMENT", "1")
                .stdin(Stdio::from(slave.try_clone().unwrap()))
                .stdout(Stdio::null())
                .stderr(Stdio::piped());
            unsafe {
                command.pre_exec(|| {
                    if libc::setsid() == -1
                        || libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as libc::c_ulong, 0)
                            == -1
                    {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let mut child = command.spawn().unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while child.try_wait().unwrap().is_none() {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("terminal setup regression exceeded deadline");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        struct FailingOutput {
            fail_write: bool,
            fail_flush: usize,
            flushes: usize,
        }
        impl Write for FailingOutput {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert!(crossterm::terminal::is_raw_mode_enabled()?);
                if self.fail_write {
                    Err(io::Error::other("injected setup write failure"))
                } else {
                    Ok(bytes.len())
                }
            }
            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                if self.flushes == self.fail_flush {
                    Err(io::Error::other("injected setup flush failure"))
                } else {
                    Ok(())
                }
            }
        }
        // macOS can revoke the slave when its controlling-session child exits.
        let original = terminal_settings();
        for (fail_write, fail_flush) in [(true, 0), (false, 1), (false, 2)] {
            let mut out = FailingOutput {
                fail_write,
                fail_flush,
                flushes: 0,
            };
            assert!(TerminalGuard::with_output(&mut out).is_err());
            assert!(!crossterm::terminal::is_raw_mode_enabled().unwrap());
            assert_terminal_settings_restored(original);
        }
    }

    struct ReplayProbe {
        inner: ratatui::backend::TestBackend,
        queries: usize,
        appended: u16,
        clears: Vec<ratatui::backend::ClearType>,
        moves_until_failure: Option<usize>,
    }

    impl Backend for ReplayProbe {
        type Error = io::Error;

        fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
        where
            I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
        {
            self.inner.draw(content).map_err(|error| match error {})
        }
        fn append_lines(&mut self, n: u16) -> io::Result<()> {
            self.appended += n;
            self.inner.append_lines(n).map_err(|error| match error {})
        }
        fn hide_cursor(&mut self) -> io::Result<()> {
            self.inner.hide_cursor().map_err(|error| match error {})
        }
        fn show_cursor(&mut self) -> io::Result<()> {
            self.inner.show_cursor().map_err(|error| match error {})
        }
        fn get_cursor_position(&mut self) -> io::Result<ratatui::layout::Position> {
            self.queries += 1;
            self.inner
                .get_cursor_position()
                .map_err(|error| match error {})
        }
        fn set_cursor_position<P: Into<ratatui::layout::Position>>(
            &mut self,
            position: P,
        ) -> io::Result<()> {
            if let Some(remaining) = self.moves_until_failure.as_mut() {
                if *remaining == 0 {
                    self.moves_until_failure = None;
                    return Err(io::Error::other("injected resize cursor failure"));
                }
                *remaining -= 1;
            }
            self.inner
                .set_cursor_position(position)
                .map_err(|error| match error {})
        }
        fn clear(&mut self) -> io::Result<()> {
            self.clear_region(ratatui::backend::ClearType::All)
        }
        fn clear_region(&mut self, clear_type: ratatui::backend::ClearType) -> io::Result<()> {
            self.clears.push(clear_type);
            self.inner
                .clear_region(clear_type)
                .map_err(|error| match error {})
        }
        fn size(&self) -> io::Result<ratatui::layout::Size> {
            self.inner.size().map_err(|error| match error {})
        }
        fn window_size(&mut self) -> io::Result<ratatui::backend::WindowSize> {
            self.inner.window_size().map_err(|error| match error {})
        }
        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush().map_err(|error| match error {})
        }
    }

    fn replay_probe_terminal() -> Terminal<ReplayBackend<ReplayProbe>> {
        Terminal::with_options(
            ReplayBackend::new(ReplayProbe {
                inner: ratatui::backend::TestBackend::new(30, 10),
                queries: 0,
                appended: 0,
                clears: Vec::new(),
                moves_until_failure: None,
            }),
            TerminalOptions {
                viewport: Viewport::Inline(4),
            },
        )
        .unwrap()
    }

    #[test]
    fn replay_reset_uses_known_origin_and_invalidates_both_buffers() {
        let mut terminal = replay_probe_terminal();
        terminal
            .insert_before(3, |buf| {
                buf.set_string(0, 0, "history", Style::default());
            })
            .unwrap();
        terminal
            .draw(|frame| frame.render_widget(Paragraph::new("live"), frame.area()))
            .unwrap();
        terminal
            .current_buffer_mut()
            .set_string(0, 3, "stale", Style::default());
        let queries = terminal.backend().inner.queries;
        let appended = terminal.backend().inner.appended;
        terminal.backend_mut().inner.clears.clear();
        reset_transcript_viewport(&mut terminal).unwrap();
        assert!(!terminal.backend().resetting);
        assert_eq!(terminal.get_frame().area(), Rect::new(0, 0, 30, 4));
        let backend = &terminal.backend().inner;
        assert_eq!(backend.queries, queries);
        assert_eq!(backend.appended, appended);
        assert_eq!(backend.clears, [ratatui::backend::ClearType::All]);
        assert_eq!(
            backend.inner.cursor_position(),
            ratatui::layout::Position::ORIGIN
        );
        for _ in 0..2 {
            let buffer = terminal.current_buffer_mut();
            assert_eq!(*buffer, ratatui::buffer::Buffer::empty(buffer.area));
            terminal.swap_buffers();
        }
        terminal
            .draw(|frame| frame.render_widget(Paragraph::new("live"), frame.area()))
            .unwrap();
        assert_eq!(
            terminal.backend().inner.inner.buffer()[(0, 0)].symbol(),
            "l"
        );
        terminal.backend_mut().get_cursor_position().unwrap();
        assert_eq!(terminal.backend().inner.queries, queries + 1);
        terminal.backend_mut().append_lines(1).unwrap();
        assert_eq!(terminal.backend().inner.appended, appended + 1);
    }

    #[test]
    fn replay_reset_restores_backend_delegation_after_resize_failure() {
        let mut terminal = replay_probe_terminal();
        for moves in [0, 1, 2] {
            terminal.backend_mut().inner.moves_until_failure = Some(moves);
            assert!(reset_transcript_viewport(&mut terminal).is_err());
            assert!(!terminal.backend().resetting);
            let queries = terminal.backend().inner.queries;
            terminal.backend_mut().get_cursor_position().unwrap();
            assert_eq!(terminal.backend().inner.queries, queries + 1);
            reset_transcript_viewport(&mut terminal).unwrap();
            assert!(!terminal.backend().resetting);
        }
    }

    #[test]
    fn transcript_geometry_guard_defers_before_autoresize_side_effects() {
        let state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        for (width, height) in [(30, 0), (0, 10), (30, 1), (20, 10)] {
            let mut terminal = replay_probe_terminal();
            let expected_width = current_transcript_pane_width(&mut terminal, &state).unwrap();
            let area = terminal.get_frame().area();
            let queries = terminal.backend().inner.queries;
            let appended = terminal.backend().inner.appended;
            terminal.backend_mut().inner.clears.clear();
            terminal.backend_mut().inner.inner.resize(width, height);

            assert_eq!(
                renderable_transcript_chunk_rows(&mut terminal, &state, expected_width).unwrap(),
                None
            );
            assert_eq!(terminal.get_frame().area(), area);
            assert_eq!(terminal.backend().inner.queries, queries);
            assert_eq!(terminal.backend().inner.appended, appended);
            assert!(terminal.backend().inner.clears.is_empty());

            terminal.backend_mut().inner.inner.resize(30, 10);
            assert_eq!(
                renderable_transcript_chunk_rows(&mut terminal, &state, expected_width).unwrap(),
                Some(10)
            );
        }
    }

    #[test]
    fn transcript_replay_geometry_survives_resize_after_reset() {
        let mut terminal = replay_probe_terminal();
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.transcript.push(Line_::Assistant {
            text: "history survives".to_string(),
            dim_prefix: false,
        });
        let width = current_transcript_pane_width(&mut terminal, &state).unwrap();
        with_transcript_replay_geometry(
            &mut terminal,
            &mut state,
            width,
            |terminal, state, width| {
                reset_transcript_viewport(terminal)?;
                // The OS size changes between display reset and the first replay chunk.
                terminal.backend_mut().inner.inner.resize(40, 10);
                rebuild_transcript(terminal, state, width)
            },
        )
        .unwrap();
        assert!(terminal.backend().replay_size.is_none());
        assert_eq!(terminal.size().unwrap(), ratatui::layout::Size::new(40, 10));
        assert_eq!(state.transcript_rendered_width, width);
        assert!(!state.transcript_needs_rebuild);
        let rendered = terminal
            .backend()
            .inner
            .inner
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("history survives"), "{rendered}");
        let changed_width = current_transcript_pane_width(&mut terminal, &state).unwrap();
        assert!(transcript_requires_rebuild(&state, changed_width));
    }

    #[test]
    fn transcript_replay_geometry_releases_snapshot_after_failure_or_deferral() {
        let mut terminal = replay_probe_terminal();
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let width = current_transcript_pane_width(&mut terminal, &state).unwrap();
        let result =
            with_transcript_replay_geometry(&mut terminal, &mut state, width, |terminal, _, _| {
                terminal.backend_mut().inner.inner.resize(20, 10);
                Err(io::Error::other("injected replay failure"))
            });
        assert!(result.is_err());
        assert!(terminal.backend().replay_size.is_none());
        assert!(state.transcript_needs_rebuild);
        assert_eq!(terminal.size().unwrap(), ratatui::layout::Size::new(20, 10));
        with_transcript_replay_geometry(&mut terminal, &mut state, width, |_, _, _| {
            panic!("stale geometry must defer before reset")
        })
        .unwrap();
        assert!(terminal.backend().replay_size.is_none());
        assert!(state.transcript_needs_rebuild);
    }

    #[test]
    fn path_picker_fuzzy_search_and_cursor_insertion() {
        let root = std::env::temp_dir().join(format!(
            "dext-path-picker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/hello world.rs"), "test").unwrap();
        std::fs::write(root.join("src/other.rs"), "test").unwrap();
        std::fs::write(root.join("src/bidi\u{202e}.rs"), "test").unwrap();
        std::fs::write(root.join("src/line\u{2028}break.rs"), "test").unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/hidden"), "test").unwrap();
        let root = root.canonicalize().unwrap();
        let cancelled = AtomicBool::new(false);
        let (choices, limited) = scan_paths(&root, &root, &cancelled);
        assert!(!limited);
        assert!(
            choices
                .iter()
                .any(|choice| choice.path == root.join("src/hello world.rs"))
        );
        assert!(
            !choices
                .iter()
                .any(|choice| choice.path == root.join(".git/hidden"))
        );
        assert!(!choices.iter().any(|choice| {
            choice.path == root.join("src/bidi\u{202e}.rs")
                || choice.path == root.join("src/line\u{2028}break.rs")
        }));
        let mut state = TuiState::new(
            "test-model".into(),
            8192,
            root.display().to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "check  today".into();
        state.cursor = "check ".len();
        start_path_picker(&mut state);
        let request_id = state.path_picker.as_ref().unwrap().request_id;
        apply_tui_message(
            &mut state,
            ToTui::PathChoices {
                request_id,
                root: root.clone(),
                directory: root.clone(),
                choices,
                truncated: false,
            },
        );
        let picker = state.path_picker.as_mut().unwrap();
        picker.query = "hwr".into();
        picker.filter();
        assert_eq!(picker.matches.len(), 1);
        assert_eq!(
            picker.choices[picker.matches[0]].path,
            root.join("src/hello world.rs")
        );
        picker.query = "hello world".into();
        picker.filter();
        assert_eq!(picker.matches.len(), 1);
        picker.query = "src/hello".into();
        picker.filter();
        assert_eq!(picker.matches.len(), 1);
        let path = picker.choices[picker.matches[0]].path.clone();
        insert_picked_path(&mut state, &path);
        assert_eq!(state.input, "check `src/hello world.rs` today");
        assert_eq!(state.cursor, "check `src/hello world.rs`".len());
        assert!(state.path_picker.is_none());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn path_picker_cancel_and_stale_result_preserve_draft() {
        let mut state = TuiState::new(
            "test-model".into(),
            8192,
            ".".into(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "draft".into();
        state.cursor = 2;
        start_path_picker(&mut state);
        let request_id = state.path_picker.as_ref().unwrap().request_id;
        handle_path_picker_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('x'), KeyModifiers::empty()),
        );
        handle_paste(&mut state, "ignore".into());
        assert_eq!(state.input, "draft");
        handle_path_picker_key(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()),
        );
        apply_tui_message(
            &mut state,
            ToTui::PathChoices {
                request_id,
                root: PathBuf::from("."),
                directory: PathBuf::from("."),
                choices: vec![],
                truncated: false,
            },
        );
        assert!(state.path_picker.is_none());
        assert_eq!(state.cursor, 2);
        start_path_picker(&mut state);
        assert!(state.path_picker.is_some());
        let (reply, _) = std::sync::mpsc::sync_channel(1);
        queue_permission_request(
            &mut state,
            "bash".into(),
            serde_json::json!({"command":"ls"}),
            reply,
        );
        assert!(state.path_picker.is_none());
        state.pending_perm = None;
        start_path_picker(&mut state);
        state.apply_event(AgentEvent::LoginInputMode {
            provider: Some("fixture".into()),
        });
        assert!(state.path_picker.is_none());
    }

    #[test]
    fn path_picker_navigation_and_root_change_reject_old_results() {
        let temp = std::env::temp_dir().join(format!(
            "dext-path-nav-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(temp.join("src")).unwrap();
        let root = temp.canonicalize().unwrap();
        let mut state = TuiState::new(
            "test-model".into(),
            8192,
            root.display().to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        start_path_picker(&mut state);
        let old_id = state.path_request_id;
        apply_tui_message(
            &mut state,
            ToTui::PathChoices {
                request_id: old_id,
                root: root.clone(),
                directory: root.clone(),
                choices: vec![PathChoice {
                    path: root.join("src"),
                    directory: true,
                }],
                truncated: false,
            },
        );
        assert!(handle_path_picker_key(
            &mut state,
            KeyEvent::new(KeyCode::Right, KeyModifiers::empty())
        ));
        assert_eq!(
            state.path_picker.as_ref().unwrap().directory,
            root.join("src")
        );
        apply_tui_message(
            &mut state,
            ToTui::PathChoices {
                request_id: old_id,
                root: root.clone(),
                directory: root.clone(),
                choices: vec![],
                truncated: false,
            },
        );
        assert!(state.path_picker.as_ref().unwrap().loading);
        assert!(handle_path_picker_key(
            &mut state,
            KeyEvent::new(KeyCode::Left, KeyModifiers::empty())
        ));
        assert_eq!(state.path_picker.as_ref().unwrap().directory, root);
        apply_tui_message(
            &mut state,
            ToTui::RootChanged(PathBuf::from("/tmp/another")),
        );
        assert!(state.path_picker.is_none());
        assert_eq!(state.sandbox_path, PathBuf::from("/tmp/another"));
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn path_picker_ranking_caps_results_and_reports_full_count() {
        let root = PathBuf::from("/project");
        let mut state = TuiState::new(
            "test-model".into(),
            8192,
            root.display().to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        start_path_picker(&mut state);
        let request_id = state.path_request_id;
        let choices = (0..PATH_RESULT_LIMIT + 5)
            .map(|index| PathChoice {
                path: root.join(format!("file-{index:03}.rs")),
                directory: false,
            })
            .collect();
        apply_tui_message(
            &mut state,
            ToTui::PathChoices {
                request_id,
                root: root.clone(),
                directory: root,
                choices,
                truncated: false,
            },
        );
        let picker = state.path_picker.as_mut().unwrap();
        assert_eq!(picker.match_count, PATH_RESULT_LIMIT + 5);
        assert_eq!(picker.matches.len(), PATH_RESULT_LIMIT);
        picker.query = "not-here".into();
        picker.filter();
        assert_eq!(picker.match_count, 0);
        assert!(picker.matches.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn path_picker_rejects_directory_replaced_by_symlink() {
        let root = std::env::temp_dir().join(format!(
            "dext-path-symlink-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let elsewhere = root.join("elsewhere");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let root = root.canonicalize().unwrap();
        let nested = root.join("nested");
        let elsewhere = root.join("elsewhere");
        std::fs::write(nested.join("file.rs"), "fixture").unwrap();
        std::fs::write(elsewhere.join("file.rs"), "fixture").unwrap();
        let (choices, _) = scan_paths(&root, &root, &AtomicBool::new(false));
        let mut state = TuiState::new(
            "test-model".into(),
            8192,
            root.display().to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "draft".into();
        state.cursor = state.input.len();
        start_path_picker(&mut state);
        let request_id = state.path_request_id;
        apply_tui_message(
            &mut state,
            ToTui::PathChoices {
                request_id,
                root: root.clone(),
                directory: root.clone(),
                choices,
                truncated: false,
            },
        );
        std::fs::remove_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &nested).unwrap();
        let path = nested.join("file.rs");
        assert!(!path_within_picker_root(&root, &path));
        insert_picked_path(&mut state, &path);
        assert_eq!(state.input, "draft");
        assert!(state.path_picker.is_some());
        let picker = state.path_picker.as_mut().unwrap();
        picker.query = "nested".into();
        picker.filter();
        assert!(handle_path_picker_key(
            &mut state,
            KeyEvent::new(KeyCode::Right, KeyModifiers::empty())
        ));
        assert_eq!(state.path_picker.as_ref().unwrap().directory, root);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn path_picker_query_uses_forward_slashes_on_windows() {
        assert_eq!(
            path_query_label(Path::new(r"src\nested\file.rs")).as_deref(),
            Some("src/nested/file.rs")
        );
        assert!(fuzzy_path_score("src/nested/file.rs", "src/nf").is_some());
    }

    #[test]
    fn path_picker_skips_symlinks_and_refuses_removed_files() {
        let root = std::env::temp_dir().join(format!(
            "dext-path-safety-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let file = root.join("gone.rs");
        std::fs::write(&file, "example").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&file, root.join("alias.rs")).unwrap();
            let (choices, _) = scan_paths(&root, &root, &AtomicBool::new(false));
            assert!(
                !choices
                    .iter()
                    .any(|choice| choice.path == root.join("alias.rs"))
            );
        }
        let mut state = TuiState::new(
            "test-model".into(),
            8192,
            root.display().to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "draft".into();
        state.cursor = state.input.len();
        start_path_picker(&mut state);
        std::fs::remove_file(&file).unwrap();
        insert_picked_path(&mut state, &file);
        assert_eq!(state.input, "draft");
        assert!(state.path_picker.is_some());
        std::fs::remove_dir_all(root).unwrap();
    }

    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::test_env_lock()
    }

    fn tool_line(
        call_tag: &str,
        name: &str,
        summary: &str,
        ok: Option<bool>,
        content: &str,
    ) -> Line_ {
        Line_::Tool {
            call_tag: call_tag.to_string(),
            name: name.to_string(),
            summary: summary.to_string(),
            ok,
            content: content.to_string(),
            group_count: 1,
            group_lines: content.lines().count(),
            group_chunks: vec![ToolChunk {
                call_tag: call_tag.to_string(),
                summary: summary.to_string(),
                content: content.to_string(),
            }],
            duration_secs: 0,
            denied: false,
            dim: false,
            density_rank: 1,
            expanded: false,
        }
    }

    fn thinking_line(text: impl Into<String>) -> Line_ {
        Line_::ThinkingUnit {
            block_id: 0,
            text: text.into(),
            section_start: true,
        }
    }

    fn answer_test_state() -> TuiState {
        let mut state = TuiState::new(
            "test-model".into(),
            100_000,
            ".".into(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state
    }

    fn answer_parts(state: &TuiState) -> String {
        state
            .transcript
            .iter()
            .chain(&state.prepared_insert_retry)
            .chain(&state.pending_insert)
            .filter_map(|line| match line {
                Line_::AnswerPart { text, .. } | Line_::Assistant { text, .. } => {
                    Some(text.as_str())
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn answer_review_stream_matches_canonical_styles_and_structure() {
        let cases = [
            "See [guide][g].\n\nAnother paragraph.\n\n[g]: https://example.com\n",
            "- first item\n- second item\n\n  second paragraph in the second item\n\nOutside.\n",
            "> quoted paragraph\n>\n> another paragraph\n\nOutside.\n",
            "Heading\n======\n\nParagraph.\n",
            "   ```mermaid\n   graph LR\n   A --> B\n   ```\n\nOutside.\n",
            "    ```mermaid\n    graph LR\n    A --> B\n    ```\n\nOutside.\n",
            "# Heading\n\n```rust\nlet x = 1;\n```\n# Next\n",
            "first line\n\n    indented code\n\nlast line\n",
            "<div>\ntext\n</div>\n\nOutside.\n",
        ];
        let mut failures = Vec::new();
        for source in cases {
            for width in [20, 60, 100] {
                let mut state = answer_test_state();
                state.transcript_rendered_width = width;
                for ch in source.chars() {
                    state.apply_event(AgentEvent::TextDelta(ch.to_string()));
                    state.set_answer_width(width);
                    state.transcript.append(&mut state.pending_insert);
                    state.transcript =
                        consolidate_progressive_answer_parts(std::mem::take(&mut state.transcript));
                }
                state.apply_event(AgentEvent::TextBlockComplete(source.into()));
                let actual = state
                    .transcript
                    .iter()
                    .chain(&state.pending_insert)
                    .flat_map(|line| line_to_text(line, width - 1).lines)
                    .collect::<Vec<_>>();
                let mut expected = Vec::new();
                push_answer_part(&mut expected, source, true, true, false, width - 1);
                if actual != expected {
                    failures.push(format!("source {source:?}, width {width}:\nactual {actual:?}\nexpected {expected:?}"));
                }
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn review_reference_injection_preserves_leading_markdown_metadata() {
        let prefix = "---\ntitle: example\n---\n\nSee [guide][g].\n";
        let definitions = "[g]: https://example.com";
        let source = format!("{prefix}\n```mermaid\ngraph LR\nA --> B\n```\n\n{definitions}");
        let expected = clean_markdown_text(hide_plain_text_code_fence_lines(text_to_static(
            from_str_with_options(
                &format!("{prefix}\n{definitions}"),
                &MarkdownOptions::new(DextMarkdownStyleSheet),
            ),
        )));
        let actual = markdown_text(&source, Style::default(), 100);
        assert!(
            actual.lines.starts_with(&expected.lines),
            "{actual:?}\n{expected:?}"
        );
    }

    #[test]
    fn review_protected_markdown_regions_do_not_transform_code_or_break_neighbors() {
        for source in [
            "> quote\n>\n> ```mermaid\n> graph LR\n> X --> Y\n> ```\n\n```mermaid\ngraph LR\nA --> B\n```",
            "    | Header | Code |\n    | --- | --- |\n    | not | a table |\n\n```mermaid\ngraph LR\nA --> B\n```",
            "- item\n\n  ```rust\n  code\n  ```\n\n| Header | Value |\n| --- | --- |\n| test | ready |\n\n```mermaid\ngraph LR\nA --> B\n```",
        ] {
            let rows = flatten_lines(&markdown_text(source, Style::default(), 100)).join("\n");
            assert_eq!(rows.matches('▶').count(), 1, "{rows}");
            assert!(!rows.contains("graph LR\nA --> B"), "{rows}");
        }
        for source in [
            "[g]: https://example.com\n\n```mermaid\ngraph LR\nA --> B\n```\n\n    indented code",
            "[g]: https://example.com\n\n```mermaid\ngraph LR\nA --> B\n```\n\n<div>\nhtml data",
        ] {
            let rows = flatten_lines(&markdown_text(source, Style::default(), 100)).join("\n");
            assert!(!rows.contains("https://example.com"), "{rows}");
        }
    }

    #[test]
    fn review_tail_rebasing_respects_near_end_skip() {
        let text = Text::from(
            (0..70_000)
                .map(|index| Line::raw(format!("row {index}")))
                .collect::<Vec<_>>(),
        );
        let rows = collect_wrapped_tail(&text, 20, 69_999, 8);
        assert_eq!(rows.len(), 1);
        assert_eq!(rendered_line_text(&rows[0]).trim_end(), "row 69999");
        let mut text = text;
        *text.lines.last_mut().unwrap() = Line::raw("…");
        let rows = collect_wrapped_tail(&text, 20, 69_999, 8);
        assert_eq!(rows.len(), 1);
        assert_eq!(rendered_line_text(&rows[0]).trim_end(), "…");
    }

    #[test]
    fn review_wrapped_tail_overflow_preserves_styles_wide_symbols_and_skip() {
        let mut text = Text::from(vec![
            Line::raw("row\n".repeat(70_000)),
            Line::from(vec![
                Span::styled("x ".repeat(70_000), Style::default().fg(Color::Green)),
                Span::styled("終端42", Style::default().fg(Color::Red)),
            ]),
        ]);
        for width in [2, 8, 20] {
            let rows = collect_wrapped_tail(&text, width, 0, 8);
            let joined = rows
                .iter()
                .map(rendered_line_text)
                .collect::<String>()
                .replace(' ', "");
            assert!(joined.contains("終端42"), "{joined}");
            assert!(
                rows.iter()
                    .flat_map(|row| &row.spans)
                    .any(|span| span.style.fg == Some(Color::Red))
            );
            assert!(rows.len() <= 9);
            assert!(
                rows.iter()
                    .all(|row| text_width(&rendered_line_text(row)) <= width as usize)
            );
        }
        assert!(collect_wrapped_tail(&text, 2, 0, 0).is_empty());
        let count = Paragraph::new(text.clone())
            .wrap(Wrap { trim: false })
            .line_count(2);
        assert!(collect_wrapped_tail(&text, 2, count, 8).is_empty());
        text.lines = (0..70_000)
            .map(|index| Line::raw(format!("row {index}")))
            .collect();
        let rows = collect_wrapped_tail(&text, 20, 0, 8);
        assert!(rendered_line_text(rows.last().unwrap()).contains("69999"));
    }

    #[test]
    fn review_nested_fence_does_not_disable_unrelated_top_level_diagram() {
        let source = "- item\n\n  ```rust\n  code\n  ```\n\n```mermaid\ngraph LR\nA --> B\n```";
        let rows = flatten_lines(&markdown_text(source, Style::default(), 100)).join("\n");
        assert!(rows.contains('▶'), "{rows}");
        assert!(!rows.contains("graph LR"), "{rows}");
    }

    #[test]
    fn review_indented_code_cannot_supply_a_mermaid_closing_fence() {
        let source = "    ```\n\n```mermaid\ngraph LR\nA --> B\n```";
        let rows = flatten_lines(&markdown_text(source, Style::default(), 100)).join("\n");
        assert!(rows.contains('▶'), "{rows}");
    }

    #[test]
    fn review_reference_definitions_are_not_appended_inside_open_code_fences() {
        let source = "[g]: https://example.com\n\n```mermaid\ngraph LR\nA --> B\n```\n\n```rust\nvisible code";
        let rows = flatten_lines(&markdown_text(source, Style::default(), 100)).join("\n");
        assert!(rows.contains("visible code"));
        assert!(!rows.contains("https://example.com"), "{rows}");
    }

    #[test]
    fn review_answer_tail_keeps_true_end_after_more_than_u16_wrapped_rows() {
        let body = format!("{}END42", "x ".repeat(80_000));
        let mut rows = Vec::new();
        push_answer_part(&mut rows, &body, true, true, false, 3);
        let tail = rows
            .iter()
            .rev()
            .take(20)
            .rev()
            .map(rendered_line_text)
            .collect::<String>();
        let tail = tail.replace("│ ", "").replace(' ', "");
        assert!(tail.contains("END42"), "{tail}");
    }

    #[test]
    fn answer_review_references_resolve_across_transformed_blocks() {
        let source =
            "See [guide][g].\n\n```mermaid\ngraph LR\nA --> B\n```\n\n[g]: https://example.com\n";
        let rows = flatten_lines(&markdown_text(source, Style::default(), 100)).join("\n");
        assert!(
            rows.contains("See guide") && rows.contains("https://example.com"),
            "{rows}"
        );
        assert!(!rows.contains("[guide][g]"));
        assert!(rows.contains('▶'));
    }

    #[test]
    fn answer_review_completion_limits_and_interrupt_markers_are_preserved() {
        let huge = format!("{}é", "x".repeat(ANSWER_DISPLAY_CAP));
        let display = bounded_answer_text(&huge, ContextMode::Standard);
        assert!(display.contains("long answer line omitted"));
        assert!(display.ends_with(ANSWER_DISPLAY_OMITTED));
        let lines = "x\n".repeat(ANSWER_LINE_LIMIT + 1);
        let display = bounded_answer_text(&lines, ContextMode::Standard);
        assert_eq!(display.matches("x\n").count(), ANSWER_LINE_LIMIT);
        assert!(display.ends_with(ANSWER_DISPLAY_OMITTED));
        for source in [huge, lines] {
            let mut state = answer_test_state();
            state.apply_event(AgentEvent::TextDelta(source));
            state.apply_event(AgentEvent::Interrupted);
            let parts = answer_parts(&state);
            assert!(parts.contains("preserved partial response"));
            assert!(parts.contains("answer display limit reached"));
        }
        let source = format!(
            "<tool_call>\n{}\nsecret payload\n</tool_call>\n\nSafe.",
            "x".repeat(THINKING_LINE_DISPLAY_BYTES + 1)
        );
        let display = bounded_answer_text(&source, ContextMode::Frugal);
        assert!(!display.contains("secret payload"));
        assert!(display.contains("Safe."));
    }

    #[test]
    fn answer_review_row_limit_is_explicit_not_silent_truncation() {
        let body = format!(
            "{}\n\n[stream ended early; preserved partial response]",
            "word ".repeat(10_000)
        );
        let mut rows = Vec::new();
        push_answer_part(&mut rows, &body, true, true, false, 8);
        assert_eq!(rows.len(), ANSWER_ROW_LIMIT + 2);
        let notice = rows
            .iter()
            .skip(ANSWER_ROW_LIMIT - 24)
            .take(25)
            .map(|row| {
                rendered_line_text(row)
                    .trim_start_matches("│ ")
                    .trim()
                    .to_string()
            })
            .collect::<String>();
        assert!(
            notice.contains("rowdisplaylimitreached")
                || notice.contains("row display limit reached"),
            "{notice}"
        );
        assert!(
            notice.replace(' ', "").contains("preservedpartialresponse"),
            "{notice}"
        );
        assert_eq!(rendered_line_text(rows.last().unwrap()), "└");
    }

    #[test]
    fn answer_review_nested_fences_preserve_markdown_context() {
        let source = "- before\n\n  ```rust\n  code\n  ```\n\n  after\n\n- next\n";
        let expected = clean_markdown_text(hide_plain_text_code_fence_lines(text_to_static(
            from_str_with_options(source, &MarkdownOptions::new(DextMarkdownStyleSheet)),
        )));
        let actual = markdown_text(source, Style::default(), 80);
        assert_eq!(actual, expected);
    }

    #[test]
    fn answer_review_indented_mermaid_is_code_not_diagram() {
        let source = "    ```mermaid\n    graph LR\n    A --> B\n    ```";
        let rows = flatten_lines(&markdown_text(source, Style::default(), 100)).join("\n");
        assert!(rows.contains("graph LR"), "{rows}");
        assert!(!rows.contains('▶'), "{rows}");
    }

    #[test]
    fn answer_stream_waits_for_real_line_endings_not_parser_eof() {
        let mut state = answer_test_state();
        state.apply_event(AgentEvent::TextDelta("# Work in".into()));
        assert!(state.pending_insert.is_empty());
        state.apply_event(AgentEvent::TextDelta(" progress\n\nNext".into()));
        assert_eq!(answer_parts(&state).trim(), "# Work in progress");
        assert_eq!(answer_stable_end("---"), 0);
        let mut state = answer_test_state();
        state.apply_event(AgentEvent::TextDelta(
            "```mermaid\ngraph LR\nA --> B\n```".into(),
        ));
        assert!(state.pending_insert.is_empty());
        state.apply_event(AgentEvent::TextDelta("not a closer\n".into()));
        assert!(state.pending_insert.is_empty());
        state.apply_event(AgentEvent::TextDelta("```\n\nDone".into()));
        assert!(answer_parts(&state).contains("not a closer"));
    }

    #[test]
    fn answer_snapshot_only_blocks_are_provisional_and_estimates_roll_back() {
        let mut state = answer_test_state();
        state.history_chars = 100;
        state.apply_event(AgentEvent::TextDelta("accepted".into()));
        state.apply_event(AgentEvent::TextBlockComplete("accepted".into()));
        state.commit_answer_preview();
        state.apply_event(AgentEvent::TextBlockComplete(
            "snapshot without deltas".into(),
        ));
        state.apply_event(AgentEvent::TextDelta("discarded".into()));
        state.apply_event(AgentEvent::TextBlockComplete("discarded".into()));
        state.apply_event(AgentEvent::HttpRetry {
            attempt: 1,
            wait_secs: 1,
            reason: "test retry".into(),
        });
        assert_eq!(answer_parts(&state), "accepted");
        assert_eq!(state.history_chars, 108);
        assert_eq!(state.provisional_answer_chars, 0);
    }

    #[test]
    fn answer_redaction_expansion_is_bounded_and_limit_survives_resize() {
        let mut state = answer_test_state();
        let raw = "to=functions.bash\n".repeat(100_000);
        assert!(raw.len() < ANSWER_DISPLAY_CAP);
        state.apply_event(AgentEvent::TextDelta(raw));
        let active = state.active_answer.as_ref().unwrap();
        assert!(active.exhausted);
        assert!(active.visible.len() <= ANSWER_DISPLAY_CAP + ANSWER_DISPLAY_OMITTED.len());
        assert_eq!(
            active
                .visible
                .matches("answer display limit reached")
                .count(),
            1
        );
        state.set_answer_width(80);
        state.set_answer_width(100);
        assert!(state.active_answer.as_ref().unwrap().exhausted);
        assert!(
            state
                .active_answer
                .as_ref()
                .unwrap()
                .visible
                .ends_with(ANSWER_DISPLAY_OMITTED)
        );
    }

    fn assert_answer_card_uninterrupted(rows: &[String]) {
        let start = rows
            .iter()
            .position(|row| row.contains("┌─ dext"))
            .expect("answer opening");
        let end = rows
            .iter()
            .enumerate()
            .skip(start + 1)
            .find(|(_, row)| row.trim() == "└")
            .map(|(index, _)| index)
            .expect("answer closing");
        assert!(
            rows[start + 1..end]
                .iter()
                .all(|row| row.trim().is_empty() || row == "│" || row.starts_with("│ ")),
            "split answer card: {rows:?}"
        );
        assert_eq!(rows.iter().filter(|row| row.contains("┌─ dext")).count(), 1);
    }

    #[test]
    fn answer_handoff_late_thinking_completion_keeps_real_scrollback_contiguous() {
        use ratatui::backend::TestBackend;
        for width in [60, 100, 160] {
            let mut terminal = Terminal::with_options(
                TestBackend::new(width, 28),
                TerminalOptions {
                    viewport: Viewport::Inline(VIEWPORT_HEIGHT),
                },
            )
            .unwrap();
            let mut state = answer_test_state();
            state.verbose = true;
            let thinking = "Considering Git Tree Status\n\nA pending paragraph without a newline.";
            let source = "Committed as 316d37e6.\n\n- Included implementation and documentation.\n- Kept evidence ignored.\n\nGit working tree is clean. Nothing pushed.";
            state.apply_event(AgentEvent::ThinkingDelta(thinking.into()));
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            let split = source.find("Git working").unwrap();
            state.apply_event(AgentEvent::TextDelta(source[..split].into()));
            state.set_answer_width(width);
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            assert!(state.transcript.iter().any(|line| matches!(line, Line_::ThinkingUnit { text, .. } if text.contains("pending paragraph"))), "thinking tail did not precede answer");
            state.apply_event(AgentEvent::TextDelta(source[split..].into()));
            state.set_answer_width(width);
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            state.apply_event(AgentEvent::ThinkingBlockComplete(thinking.into()));
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            state.apply_event(AgentEvent::TextBlockComplete(source.into()));
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            let mut rows = [terminal.backend().scrollback(), terminal.backend().buffer()]
                .into_iter()
                .flat_map(|buffer| buffer_to_lines(buffer, buffer.area))
                .map(|row| rendered_line_text(&row).trim_end().to_string())
                .collect::<Vec<_>>();
            while rows.last().is_some_and(|row| row.is_empty()) {
                rows.pop();
            }
            assert_answer_card_uninterrupted(&rows);
            assert_eq!(
                rows.iter()
                    .filter(|row| row.contains("pending paragraph"))
                    .count(),
                1
            );
            assert!(
                !state.transcript_needs_rebuild,
                "normal completion repainted history"
            );
            let expected = state
                .transcript
                .iter()
                .flat_map(|line| line_to_text(line, width - 1).lines)
                .map(|row| rendered_line_text(&row).trim_end().to_string())
                .collect::<Vec<_>>();
            assert_eq!(
                rows, expected,
                "native scrollback differs from replay source"
            );
        }
    }

    #[test]
    fn answer_handoff_genuinely_late_thinking_waits_until_card_closes() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.transcript_rendered_width = 80;
        let source = "First answer paragraph.\n\nSecond answer paragraph.";
        state.apply_event(AgentEvent::TextDelta(source.into()));
        state.set_answer_width(80);
        state.transcript.append(&mut state.pending_insert);
        state.apply_event(AgentEvent::ThinkingDelta("Late reasoning.\n".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Late reasoning.\n".into(),
        ));
        assert!(
            !state
                .pending_insert
                .iter()
                .any(|line| matches!(line, Line_::ThinkingUnit { .. })),
            "thinking entered an open card"
        );
        state.apply_event(AgentEvent::TextBlockComplete(source.into()));
        let rows = state
            .transcript
            .iter()
            .chain(&state.pending_insert)
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        let close = rows.iter().position(|row| row == "└").unwrap();
        let late = rows
            .iter()
            .position(|row| row.contains("Late reasoning"))
            .unwrap();
        assert!(late > close);
    }

    #[test]
    fn answer_handoff_toggle_and_correction_stay_before_pending_retry_and_history() {
        for location in 0..3 {
            let mut state = answer_test_state();
            state.verbose = true;
            state.transcript_rendered_width = 80;
            let raw = "Title\n\nOriginal paragraph.";
            let source = "First answer.\n\nLast answer.";
            state.apply_event(AgentEvent::ThinkingDelta(raw.into()));
            state.apply_event(AgentEvent::TextDelta(source.into()));
            match location {
                0 => {}
                1 => state
                    .prepared_insert_retry
                    .append(&mut state.pending_insert),
                _ => state.transcript.append(&mut state.pending_insert),
            }
            state.verbose = false;
            state.sync_active_thinking_visibility();
            assert!(
                !state
                    .transcript
                    .iter()
                    .chain(&state.prepared_insert_retry)
                    .chain(&state.pending_insert)
                    .any(|line| matches!(line, Line_::ThinkingUnit { .. }))
            );
            state.verbose = true;
            state.sync_active_thinking_visibility();
            assert_eq!(state.streaming_thinking, raw);
            state.apply_event(AgentEvent::ThinkingBlockComplete(
                "Title\n\nCorrected paragraph.".into(),
            ));
            state.apply_event(AgentEvent::TextBlockComplete(source.into()));
            let rows = state
                .transcript
                .iter()
                .chain(&state.prepared_insert_retry)
                .chain(&state.pending_insert)
                .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
                .collect::<Vec<_>>();
            assert_answer_card_uninterrupted(&rows);
            let answer = rows.iter().position(|row| row.contains("┌─ dext")).unwrap();
            let corrected = rows
                .iter()
                .position(|row| row.contains("Corrected paragraph"))
                .unwrap();
            assert!(corrected < answer);
            assert!(!rows.iter().any(|row| row.contains("Original paragraph")));
            assert_eq!(rows.iter().filter(|row| row.contains("Title")).count(), 1);
            assert_eq!(
                rows.iter().filter(|row| row.trim().is_empty()).count(),
                1,
                "extra seam gaps: {rows:?}"
            );
        }
    }

    #[test]
    fn answer_handoff_keeps_raw_decoder_and_frugal_privacy_across_late_xml_close() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.context_mode = ContextMode::Frugal;
        state.transcript_rendered_width = 80;
        let raw = "Safe thought.\n\n<tool_call>secret payload";
        state.apply_event(AgentEvent::ThinkingDelta(raw.into()));
        let source = "Visible answer.\n\nEnding.";
        state.apply_event(AgentEvent::TextDelta(source.into()));
        assert_eq!(state.streaming_thinking, raw);
        assert_eq!(
            state
                .active_thinking
                .as_ref()
                .unwrap()
                .decoder
                .open_display_text()
                .as_deref(),
            Some("<tool_call>secret payload")
        );
        let late = " more secret</tool_call>\n\nSafe late thought.\n";
        state.apply_event(AgentEvent::ThinkingDelta(late.into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(format!("{raw}{late}")));
        state.apply_event(AgentEvent::TextBlockComplete(source.into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert!(!rows.iter().any(|row| row.contains("secret")), "{rows:?}");
        let close = rows.iter().position(|row| row == "└").unwrap();
        let late = rows
            .iter()
            .position(|row| row.contains("Safe late thought"))
            .unwrap();
        assert!(late > close);
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("tool call redacted"))
                .count(),
            1
        );
    }

    #[test]
    fn answer_handoff_retry_empty_and_abort_remove_provisional_presentations() {
        for event in [
            AgentEvent::HttpRetry {
                attempt: 1,
                wait_secs: 1,
                reason: "test".into(),
            },
            AgentEvent::RuntimeControlApplied {
                commands: 1,
                model_changed: true,
                effort_changed: false,
                mode_changed: false,
                stream_aborted: true,
            },
        ] {
            let mut state = answer_test_state();
            state.verbose = true;
            state.apply_event(AgentEvent::ThinkingDelta("Title\n\nPending tail.".into()));
            state.apply_event(AgentEvent::TextDelta("Provisional answer.\n\nTail.".into()));
            state.transcript.append(&mut state.pending_insert);
            state.apply_event(AgentEvent::ThinkingDelta("\nLate unit.\n".into()));
            state.apply_event(AgentEvent::ThinkingBlockComplete(
                "Title\n\nPending tail.\nLate unit.\n".into(),
            ));
            state.apply_event(event);
            assert!(
                !state
                    .transcript
                    .iter()
                    .chain(&state.pending_insert)
                    .chain(&state.prepared_insert_retry)
                    .any(|line| matches!(
                        line,
                        Line_::ThinkingUnit { .. } | Line_::AnswerPart { .. }
                    ))
            );
            assert!(state.provisional_thinking.is_empty());
            assert!(state.active_answer.is_none());
        }
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Removed thinking.".into()));
        state.apply_event(AgentEvent::TextDelta("Kept answer.\n\nEnding.".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(String::new()));
        state.apply_event(AgentEvent::TextBlockComplete(
            "Kept answer.\n\nEnding.".into(),
        ));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert!(!rows.iter().any(|row| row.contains("Removed thinking")));
    }

    #[test]
    fn answer_handoff_failed_turn_keeps_sealed_late_units_outside_partial_card() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Initial tail.".into()));
        state.apply_event(AgentEvent::TextDelta("Partial answer.\n\nTail.".into()));
        state.apply_event(AgentEvent::ThinkingDelta(
            "\nLate sealed line.\nUnsealed line".into(),
        ));
        state.apply_event(AgentEvent::TurnEnd {
            usage: Usage::default(),
            failed: true,
        });
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        let close = rows.iter().position(|row| row == "└").unwrap();
        assert!(
            rows.iter()
                .position(|row| row.contains("Late sealed line"))
                .unwrap()
                > close
        );
        assert!(!rows.iter().any(|row| row.contains("Unsealed line")));
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Initial tail"))
                .count(),
            1
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("preserved partial response"))
        );
    }

    #[test]
    fn answer_handoff_contiguity_check_catches_unrelated_rows() {
        let mut state = answer_test_state();
        state.transcript_rendered_width = 80;
        let source = "First paragraph.\n\nLast paragraph.";
        state.apply_event(AgentEvent::TextDelta(source.into()));
        state.transcript.append(&mut state.pending_insert);
        state.queue(Line_::Warn("intervening warning".into()));
        assert!(!state.answer_matches_canonical(state.active_answer.as_ref().unwrap(), source));
        state.apply_event(AgentEvent::TextBlockComplete(source.into()));
        let rows = state
            .transcript
            .iter()
            .chain(&state.pending_insert)
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
    }

    #[test]
    fn answer_handoff_continued_line_reconciles_once_and_stays_bounded() {
        for raw in [
            "研究 line".into(),
            "x".repeat(THINKING_LINE_DISPLAY_BYTES + 1),
        ] {
            let mut state = answer_test_state();
            state.verbose = true;
            state.apply_event(AgentEvent::ThinkingDelta(raw.clone()));
            state.apply_event(AgentEvent::TextDelta(
                "First answer.\n\nLast answer.".into(),
            ));
            state.transcript.append(&mut state.pending_insert);
            state.apply_event(AgentEvent::ThinkingDelta(" continuation".into()));
            state.apply_event(AgentEvent::ThinkingBlockComplete(format!(
                "{raw} continuation"
            )));
            state.apply_event(AgentEvent::TextBlockComplete(
                "First answer.\n\nLast answer.".into(),
            ));
            let rows = state
                .transcript
                .iter()
                .chain(&state.pending_insert)
                .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
                .collect::<Vec<_>>();
            assert_answer_card_uninterrupted(&rows);
            assert_eq!(state.provisional_thinking[0].units.len(), 1);
            assert!(
                state.provisional_thinking[0].units[0].text.len() <= THINKING_LINE_DISPLAY_BYTES
            );
            if raw.starts_with('x') {
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.contains("long thinking line omitted"))
                        .count(),
                    1
                );
            } else {
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.contains("研究 line continuation"))
                        .count(),
                    1
                );
            }
        }
    }

    #[test]
    fn answer_handoff_hidden_completion_does_not_reveal_old_thinking_on_next_answer() {
        let mut state = answer_test_state();
        state.verbose = false;
        state.apply_event(AgentEvent::ThinkingDelta("Hidden first thought.".into()));
        state.apply_event(AgentEvent::TextDelta("First answer.".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Hidden first thought.".into(),
        ));
        state.apply_event(AgentEvent::TextBlockComplete("First answer.".into()));
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Visible second thought.".into()));
        state.apply_event(AgentEvent::TextBlockComplete("Second answer.".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert!(
            !rows.iter().any(|row| row.contains("Hidden first thought")),
            "{rows:?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Visible second thought"))
                .count(),
            1
        );
    }

    #[test]
    fn answer_handoff_active_resize_and_correction_replay_remain_contiguous() {
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::with_options(
            ReplayBackend::new(TestBackend::new(100, 28)),
            TerminalOptions {
                viewport: Viewport::Inline(VIEWPORT_HEIGHT),
            },
        )
        .unwrap();
        let mut state = answer_test_state();
        state.verbose = true;
        let raw = "Title\n\nPending paragraph.";
        let source = "First answer paragraph.\n\nLast answer paragraph.";
        state.apply_event(AgentEvent::ThinkingDelta(raw.into()));
        state.apply_event(AgentEvent::TextDelta(source.into()));
        state.set_answer_width(100);
        flush_pending_insert(&mut terminal, &mut state, 100).unwrap();
        for width in [60, 160, 100] {
            terminal.backend_mut().inner.resize(width, 28);
            state.set_answer_width(width);
            rebuild_transcript_from_origin(&mut terminal, &mut state, width).unwrap();
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            assert!(!state.transcript_needs_rebuild);
        }
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Corrected title\n\nCorrected paragraph.".into(),
        ));
        state.apply_event(AgentEvent::TextBlockComplete(source.into()));
        state.set_answer_width(100);
        rebuild_transcript_from_origin(&mut terminal, &mut state, 100).unwrap();
        flush_pending_insert(&mut terminal, &mut state, 100).unwrap();
        let mut rows = [
            &terminal.backend().inner.scrollback(),
            &terminal.backend().inner.buffer(),
        ]
        .into_iter()
        .flat_map(|buffer| buffer_to_lines(buffer, buffer.area))
        .map(|row| rendered_line_text(&row).trim_end().to_string())
        .collect::<Vec<_>>();
        while rows.last().is_some_and(|row| row.is_empty()) {
            rows.pop();
        }
        assert_answer_card_uninterrupted(&rows);
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Corrected paragraph"))
                .count(),
            1
        );
        assert!(!rows.iter().any(|row| row.contains("Pending paragraph")));
        let expected = state
            .transcript
            .iter()
            .flat_map(|line| line_to_text(line, 99).lines)
            .map(|row| rendered_line_text(&row).trim_end().to_string())
            .collect::<Vec<_>>();
        assert_eq!(rows, expected);
    }

    #[test]
    fn answer_handoff_sealed_line_continuation_survives_turn_boundary() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Initial tail".into()));
        state.apply_event(AgentEvent::TextDelta("Partial answer.\n\nTail.".into()));
        state.apply_event(AgentEvent::ThinkingDelta(
            " continuation\nLate sealed line.\n".into(),
        ));
        state.apply_event(AgentEvent::TurnEnd {
            usage: Usage::default(),
            failed: true,
        });
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Initial tail continuation"))
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Late sealed line"))
                .count(),
            1
        );
    }

    #[test]
    fn answer_handoff_interruption_discards_thinking_without_splitting_partial_answer() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Discarded initial tail.".into()));
        state.apply_event(AgentEvent::TextDelta("Partial answer.\n\nTail.".into()));
        state.transcript.append(&mut state.pending_insert);
        state.apply_event(AgentEvent::ThinkingDelta("\nDiscarded late line.\n".into()));
        state.apply_event(AgentEvent::Interrupted);
        let rows = state
            .transcript
            .iter()
            .chain(&state.pending_insert)
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert!(!rows.iter().any(|row| row.contains("Discarded")));
        assert!(
            rows.iter()
                .any(|row| row.contains("preserved partial response"))
        );
        assert!(state.provisional_thinking.is_empty() && state.active_thinking.is_none());
    }

    #[test]
    fn answer_handoff_review_empty_delta_does_not_take_over_thinking() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Still thinking".into()));
        state.apply_event(AgentEvent::TextDelta(String::new()));
        assert!(
            state.active_answer.is_none(),
            "an empty delta opened an answer"
        );
        assert!(state.active_thinking.as_ref().unwrap().handoff.is_none());
        let live = live_indicator_detail(&state, 80)
            .iter()
            .map(rendered_line_text)
            .collect::<String>();
        assert!(live.contains("Still thinking"), "{live}");
    }

    #[test]
    fn answer_handoff_review_late_open_thinking_is_visible_after_card_closes() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Initial thought".into()));
        state.apply_event(AgentEvent::TextDelta("Answer".into()));
        state.apply_event(AgentEvent::ThinkingDelta("\n\nLater open thought".into()));
        state.apply_event(AgentEvent::TextBlockComplete("Answer".into()));
        let live = live_indicator_detail(&state, 80)
            .iter()
            .map(rendered_line_text)
            .collect::<String>();
        assert!(
            live.contains("Later open thought"),
            "late open thought vanished: {live}"
        );
        assert!(
            !live.contains("Initial thought"),
            "handed-off thought duplicated: {live}"
        );
    }

    #[test]
    fn answer_handoff_review_reconciled_boundary_survives_hide_show() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Initial thought".into()));
        state.apply_event(AgentEvent::TextDelta("Answer".into()));
        state.apply_event(AgentEvent::ThinkingDelta(
            " extended\nLate sealed thought\n".into(),
        ));
        state.apply_event(AgentEvent::TextBlockComplete("Answer".into()));
        for visible in [false, true] {
            state.verbose = visible;
            state.sync_active_thinking_visibility();
        }
        let shown = state
            .pending_insert
            .iter()
            .filter_map(|line| match line {
                Line_::ThinkingUnit { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(shown, ["Initial thought extended", "Late sealed thought"]);
    }

    #[test]
    fn answer_handoff_review_replacement_card_never_receives_unanchored_correction() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.transcript_rendered_width = 80;
        state.apply_event(AgentEvent::ThinkingDelta("Thought".into()));
        state.apply_event(AgentEvent::TextDelta("Discarded answer.\n\nTail.".into()));
        state.apply_event(AgentEvent::TextBlockComplete(String::new()));
        state.apply_event(AgentEvent::TextDelta("Replacement answer.\n\nTail.".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Corrected thought".into(),
        ));
        state.apply_event(AgentEvent::TextBlockComplete(
            "Replacement answer.\n\nTail.".into(),
        ));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        let correction = rows
            .iter()
            .position(|row| row.contains("Corrected thought"))
            .unwrap();
        let opening = rows.iter().position(|row| row.contains("┌─ dext")).unwrap();
        assert!(
            correction < opening,
            "correction lost its new boundary: {rows:?}"
        );
    }

    #[test]
    fn answer_handoff_review_turn_start_settles_previous_deferred_units() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::TextDelta("Partial answer.\n\nTail.".into()));
        state.apply_event(AgentEvent::ThinkingDelta(
            "Deferred sealed thought\n".into(),
        ));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Deferred sealed thought\n".into(),
        ));
        state.apply_event(AgentEvent::TurnStart);
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Deferred sealed thought"))
                .count(),
            1
        );
    }

    #[test]
    fn answer_handoff_review_each_card_gets_its_own_pending_tail() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("First thought".into()));
        state.apply_event(AgentEvent::TextBlockComplete("First answer".into()));
        state.apply_event(AgentEvent::ThinkingDelta("\n\nSecond thought".into()));
        state.apply_event(AgentEvent::TextDelta("Second answer\n\nTail".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "First thought\n\nSecond thought".into(),
        ));
        state.apply_event(AgentEvent::TextBlockComplete(
            "Second answer\n\nTail".into(),
        ));
        state.verbose = false;
        // Completed blocks are unchanged by the active-only toggle.
        state.sync_active_thinking_visibility();
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        let openings = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.contains("┌─ dext"))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        assert_eq!(openings.len(), 2);
        let second = rows
            .iter()
            .position(|row| row.contains("Second thought"))
            .unwrap();
        assert!(openings[0] < second && second < openings[1], "{rows:?}");
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("First thought"))
                .count(),
            1
        );
    }

    #[test]
    fn answer_handoff_review_multiple_boundaries_hide_show_preserves_grouping() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("First thought".into()));
        state.apply_event(AgentEvent::TextBlockComplete("First answer".into()));
        state.apply_event(AgentEvent::ThinkingDelta("\n\nSecond thought".into()));
        state.apply_event(AgentEvent::TextDelta("Second answer\n\nTail".into()));
        state.apply_event(AgentEvent::ThinkingDelta(
            " extended\n\nLate thought\n".into(),
        ));
        state.apply_event(AgentEvent::TextBlockComplete(
            "Second answer\n\nTail".into(),
        ));
        for visible in [false, true] {
            state.verbose = visible;
            state.sync_active_thinking_visibility();
        }
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        let openings = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.contains("┌─ dext"))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let first = rows
            .iter()
            .position(|row| row.contains("First thought"))
            .unwrap();
        let second = rows
            .iter()
            .position(|row| row.contains("Second thought extended"))
            .unwrap();
        let late = rows
            .iter()
            .position(|row| row.contains("Late thought"))
            .unwrap();
        assert!(
            first < openings[0]
                && openings[0] < second
                && second < openings[1]
                && openings[1] < late,
            "{rows:?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("First thought"))
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Late thought"))
                .count(),
            1
        );
    }

    #[test]
    fn answer_handoff_review_mode_change_rebuilds_entire_handed_prefix_before_answer() {
        let mut state = answer_test_state();
        state.verbose = true;
        let raw = "Before <tool_call>secret</tool_call> After";
        state.apply_event(AgentEvent::ThinkingDelta(raw.into()));
        state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
        state.context_mode = ContextMode::Frugal;
        state.sync_active_thinking_visibility();
        state.apply_event(AgentEvent::ThinkingBlockComplete(raw.into()));
        state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        let opening = rows.iter().position(|row| row.contains("┌─ dext")).unwrap();
        assert!(
            rows.iter().position(|row| row.contains("After")).unwrap() < opening,
            "{rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("secret")), "{rows:?}");
    }

    #[test]
    fn answer_handoff_review_shortened_unicode_correction_resets_valid_offsets() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Long first thought".into()));
        state.apply_event(AgentEvent::TextDelta("Answer".into()));
        state.apply_event(AgentEvent::ThinkingDelta("\nLate thought\n".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete("短".into()));
        state.apply_event(AgentEvent::TextBlockComplete("Answer".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert_eq!(rows.iter().filter(|row| row.contains('短')).count(), 1);
        assert!(!rows.iter().any(|row| row.contains("thought")));
    }

    #[test]
    fn answer_handoff_review_same_line_expansion_is_not_split_at_old_unit_count() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.context_mode = ContextMode::Frugal;
        state.apply_event(AgentEvent::ThinkingDelta("<tool_call>hidden".into()));
        state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
        state.apply_event(AgentEvent::ThinkingDelta(
            "</tool_call> Safe continuation\nLate thought\n".into(),
        ));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "<tool_call>hidden</tool_call> Safe continuation\nLate thought\n".into(),
        ));
        state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        let opening = rows.iter().position(|row| row.contains("┌─ dext")).unwrap();
        assert!(
            rows.iter()
                .position(|row| row.contains("Safe continuation"))
                .unwrap()
                < opening,
            "same logical line split: {rows:?}"
        );
        assert!(
            rows.iter()
                .position(|row| row.contains("Late thought"))
                .unwrap()
                > opening
        );
        assert!(!rows.iter().any(|row| row.contains("hidden")));
    }

    #[test]
    fn answer_handoff_review_unsealed_continuation_does_not_duplicate_handed_line_live() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Original thought".into()));
        state.apply_event(AgentEvent::TextDelta("Answer".into()));
        state.apply_event(AgentEvent::ThinkingDelta(" continued".into()));
        state.apply_event(AgentEvent::TextBlockComplete("Answer".into()));
        let live = live_indicator_detail(&state, 80)
            .iter()
            .map(rendered_line_text)
            .collect::<String>();
        assert!(
            !live.contains("Original thought"),
            "continued handoff duplicated live: {live}"
        );
        state.apply_event(AgentEvent::ThinkingDelta("\nNew open thought".into()));
        let live = live_indicator_detail(&state, 80)
            .iter()
            .map(rendered_line_text)
            .collect::<String>();
        assert!(live.contains("New open thought"), "{live}");
    }

    #[test]
    fn answer_handoff_review_blank_and_redacted_boundaries_remain_resource_bounded() {
        let mut state = answer_test_state();
        state.verbose = false;
        state.context_mode = ContextMode::Frugal;
        state.apply_event(AgentEvent::ThinkingDelta("<tool_call>\n".into()));
        for _ in 0..100 {
            state.apply_event(AgentEvent::ThinkingDelta("private\n".into()));
            state.apply_event(AgentEvent::TextBlockComplete("Answer".into()));
        }
        let active = state.active_thinking.as_ref().unwrap();
        let handoff = active.handoff.as_ref().unwrap();
        assert!(handoff.units.len() <= THINKING_UNIT_DISPLAY_CAP + 1);
        assert_eq!(
            handoff.boundaries.len(),
            1,
            "redacted lines allocated boundaries"
        );
        assert_eq!(
            state.streaming_thinking,
            format!("<tool_call>\n{}", "private\n".repeat(100))
        );
    }

    #[test]
    fn answer_handoff_review_line_boundaries_match_decoder_and_tail_caps() {
        for raw in ["", "a", "a\r", "a\r\nb\nc\u{2028}d\u{2029}e", "a\n\n"] {
            let mut decoded = 0;
            let mut decoder = ThinkingLineDecoder::default();
            decoder.push(raw, |_| decoded += 1);
            decoded += decoder.finish().len();
            assert_eq!(thinking_line_boundaries(raw).count(), decoded, "{raw:?}");
            assert!(thinking_line_boundaries(raw).all(|end| raw.is_char_boundary(end)));
        }
        let mut active = ActiveThinking::new(1, ContextMode::Frugal);
        active.push(&"line\n".repeat(THINKING_UNIT_DISPLAY_CAP));
        active.push("Before <tool_call>hidden</tool_call> After");
        let tail = active.finished_tail();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].text, THINKING_UNITS_OMITTED);
        assert!(
            active
                .decoder
                .open_display_text()
                .unwrap()
                .contains("Before")
        );
        active.finish();
        assert!(active.finished_tail().is_empty());
    }

    #[test]
    fn answer_handoff_review_repeated_cards_toggle_mode_and_correction_preserve_all_units() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.context_mode = ContextMode::Frugal;
        let mut raw = String::new();
        for index in 0..8 {
            let thought =
                format!("Thought{index:02} <tool_call>hidden</tool_call> Safe{index:02}\n\n");
            raw.push_str(&thought);
            state.apply_event(AgentEvent::ThinkingDelta(thought));
            state.apply_event(AgentEvent::TextBlockComplete(format!("Answer{index:02}")));
            state.verbose = false;
            state.sync_active_thinking_visibility();
            state.verbose = true;
            state.sync_active_thinking_visibility();
        }
        raw.push_str("Later final thought");
        state.apply_event(AgentEvent::ThinkingDelta("Later final thought".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(raw));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        for index in 0..8 {
            let thought = rows
                .iter()
                .position(|row| row.contains(&format!("Thought{index:02}")))
                .unwrap();
            let safe = rows
                .iter()
                .position(|row| row.contains(&format!("Safe{index:02}")))
                .unwrap();
            let answer = rows
                .iter()
                .position(|row| row.contains(&format!("Answer{index:02}")))
                .unwrap();
            assert!(thought < safe && safe < answer, "{rows:?}");
            assert_eq!(
                rows.iter()
                    .filter(|row| row.contains(&format!("Thought{index:02}")))
                    .count(),
                1
            );
        }
        assert!(!rows.iter().any(|row| row.contains("hidden")));
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Later final thought"))
                .count(),
            1
        );
    }

    #[test]
    fn answer_handoff_review_hidden_completed_block_is_not_resurrected_after_toggle() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::TextDelta("First answer\n\nTail".into()));
        state.apply_event(AgentEvent::ThinkingDelta(
            "Hidden completed thinking\n".into(),
        ));
        state.verbose = false;
        state.sync_active_thinking_visibility();
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Hidden completed thinking\n".into(),
        ));
        state.verbose = true;
        state.apply_event(AgentEvent::TextBlockComplete("First answer\n\nTail".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert!(!rows.iter().any(|row| row.contains("Hidden completed")));
    }

    #[test]
    fn answer_handoff_review_crlf_and_unicode_boundaries_survive_late_completion_and_toggle() {
        for newline in ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}"] {
            let mut state = answer_test_state();
            state.verbose = true;
            let initial = format!("Title{newline}{newline}研究 thought");
            state.apply_event(AgentEvent::ThinkingDelta(initial.clone()));
            state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
            state.apply_event(AgentEvent::ThinkingDelta(format!(
                " continuation{newline}Later thought{newline}"
            )));
            state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
            for visible in [false, true] {
                state.verbose = visible;
                state.sync_active_thinking_visibility();
            }
            state.apply_event(AgentEvent::ThinkingBlockComplete(format!(
                "{initial} continuation{newline}Later thought{newline}"
            )));
            let rows = state
                .pending_insert
                .iter()
                .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
                .collect::<Vec<_>>();
            assert_answer_card_uninterrupted(&rows);
            assert_eq!(
                rows.iter()
                    .filter(|row| row.contains("研究 thought continuation"))
                    .count(),
                1,
                "{rows:?}"
            );
            assert_eq!(
                rows.iter()
                    .filter(|row| row.contains("Later thought"))
                    .count(),
                1,
                "{rows:?}"
            );
        }
    }

    #[test]
    fn answer_handoff_review_mode_change_preserves_two_card_boundaries_and_privacy() {
        let mut state = answer_test_state();
        state.verbose = true;
        let first = "One <tool_call>secret1</tool_call> Safe1";
        let second = "Two <tool_call>secret2</tool_call> Safe2";
        state.apply_event(AgentEvent::ThinkingDelta(first.into()));
        state.apply_event(AgentEvent::TextBlockComplete("First answer".into()));
        state.apply_event(AgentEvent::ThinkingDelta(format!("\n\n{second}")));
        state.apply_event(AgentEvent::TextDelta("Second answer\n\nTail".into()));
        state.context_mode = ContextMode::Frugal;
        state.sync_active_thinking_visibility();
        state.apply_event(AgentEvent::ThinkingBlockComplete(format!(
            "{first}\n\n{second}"
        )));
        state.apply_event(AgentEvent::TextBlockComplete(
            "Second answer\n\nTail".into(),
        ));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        let openings = rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.contains("┌─ dext"))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        assert_eq!(openings.len(), 2);
        let safe1 = rows.iter().position(|row| row.contains("Safe1")).unwrap();
        let safe2 = rows.iter().position(|row| row.contains("Safe2")).unwrap();
        assert!(
            safe1 < openings[0] && openings[0] < safe2 && safe2 < openings[1],
            "{rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("secret")), "{rows:?}");
    }

    #[test]
    fn answer_handoff_review_post_answer_thinking_deltas_reconcile_without_waiting_for_completion()
    {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Original thought".into()));
        state.apply_event(AgentEvent::TextBlockComplete("Answer".into()));
        state.apply_event(AgentEvent::ThinkingDelta(
            " continued\nLater sealed thought\n".into(),
        ));
        let shown = state
            .pending_insert
            .iter()
            .filter_map(|line| match line {
                Line_::ThinkingUnit { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            shown,
            ["Original thought continued", "Later sealed thought"]
        );
    }

    #[test]
    fn answer_handoff_review_split_crlf_keeps_one_boundary_and_open_tail() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Thought\r".into()));
        state.apply_event(AgentEvent::TextDelta("Answer".into()));
        state.apply_event(AgentEvent::ThinkingDelta("\nLater open thought".into()));
        state.apply_event(AgentEvent::TextBlockComplete("Answer".into()));
        for visible in [false, true] {
            state.verbose = visible;
            state.sync_active_thinking_visibility();
        }
        let live = live_indicator_detail(&state, 80)
            .iter()
            .map(rendered_line_text)
            .collect::<String>();
        assert!(live.contains("Later open thought"), "{live}");
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Thought\r\nLater open thought".into(),
        ));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert_eq!(
            rows.iter().filter(|row| row.contains("• Thought")).count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Later open thought"))
                .count(),
            1
        );
    }

    #[test]
    fn answer_handoff_review_multiple_cards_match_native_history_after_active_toggle() {
        use ratatui::backend::TestBackend;
        for width in [60, 100, 160] {
            let mut terminal = Terminal::with_options(
                ReplayBackend::new(TestBackend::new(width, 28)),
                TerminalOptions {
                    viewport: Viewport::Inline(VIEWPORT_HEIGHT),
                },
            )
            .unwrap();
            let mut state = answer_test_state();
            state.verbose = true;
            state.apply_event(AgentEvent::ThinkingDelta("First thought".into()));
            state.apply_event(AgentEvent::TextBlockComplete("First answer".into()));
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            state.apply_event(AgentEvent::ThinkingDelta("\n\nSecond thought".into()));
            let second = "Second answer.\n\nFinal paragraph.";
            state.apply_event(AgentEvent::TextDelta(second.into()));
            state.set_answer_width(width);
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            state.apply_event(AgentEvent::ThinkingDelta(
                " extended\n\nLater thought\n".into(),
            ));
            state.apply_event(AgentEvent::TextBlockComplete(second.into()));
            state.set_answer_width(width);
            rebuild_transcript_from_origin(&mut terminal, &mut state, width).unwrap();
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            for visible in [false, true] {
                state.verbose = visible;
                state.sync_active_thinking_visibility();
                state.set_answer_width(width);
                rebuild_transcript_from_origin(&mut terminal, &mut state, width).unwrap();
                flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            }
            state.apply_event(AgentEvent::ThinkingBlockComplete(
                "First thought\n\nSecond thought extended\n\nLater thought\n".into(),
            ));
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            let mut rows = [
                terminal.backend().inner.scrollback(),
                terminal.backend().inner.buffer(),
            ]
            .into_iter()
            .flat_map(|buffer| buffer_to_lines(buffer, buffer.area))
            .map(|row| rendered_line_text(&row).trim_end().to_string())
            .collect::<Vec<_>>();
            while rows.last().is_some_and(|row| row.is_empty()) {
                rows.pop();
            }
            let expected = state
                .transcript
                .iter()
                .flat_map(|line| line_to_text(line, width - 1).lines)
                .map(|row| rendered_line_text(&row).trim_end().to_string())
                .collect::<Vec<_>>();
            assert_eq!(rows, expected, "native/replay mismatch at {width}");
            let openings = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.contains("┌─ dext"))
                .map(|(index, _)| index)
                .collect::<Vec<_>>();
            let second_thought = rows
                .iter()
                .position(|row| row.contains("Second thought extended"))
                .unwrap();
            assert!(openings[0] < second_thought && second_thought < openings[1]);
            assert_eq!(
                rows.iter()
                    .filter(|row| row.contains("Later thought"))
                    .count(),
                1
            );
        }
    }

    #[test]
    fn answer_handoff_audit_empty_preview_commit_does_not_drop_deferred_thinking() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
        state.apply_event(AgentEvent::ThinkingDelta("Deferred thought\n".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Deferred thought\n".into(),
        ));
        state.apply_event(AgentEvent::ThinkingPreviewCommitted);
        state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Deferred thought"))
                .count(),
            1,
            "{rows:?}"
        );
    }

    #[test]
    fn answer_handoff_audit_whitespace_answer_does_not_discard_earlier_provisional_card() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::TextBlockComplete(
            "Earlier complete answer".into(),
        ));
        state.apply_event(AgentEvent::TextDelta(" \n\n".into()));
        state.apply_event(AgentEvent::TurnEnd {
            failed: false,
            usage: Usage::default(),
        });
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Earlier complete answer"))
                .count(),
            1,
            "{rows:?}"
        );
    }

    #[test]
    fn answer_handoff_audit_hidden_completed_handoff_not_restored_by_later_answer() {
        let mut state = answer_test_state();
        state.verbose = false;
        state.apply_event(AgentEvent::ThinkingDelta("Hidden thought".into()));
        state.apply_event(AgentEvent::TextBlockComplete("Answer1".into()));
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta(
            " continuation\nLater thought\n".into(),
        ));
        state.apply_event(AgentEvent::TextBlockComplete("Answer2".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Hidden thought continuation\nLater thought\n".into(),
        ));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Hidden thought continuation"))
                .count(),
            1,
            "{rows:?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Later thought"))
                .count(),
            1,
            "{rows:?}"
        );
    }

    #[test]
    fn answer_handoff_audit_committed_deferred_thinking_survives_retry_and_abort() {
        for event in [
            AgentEvent::HttpRetry {
                attempt: 1,
                wait_secs: 1,
                reason: "test".into(),
            },
            AgentEvent::RuntimeControlApplied {
                commands: 1,
                model_changed: true,
                effort_changed: false,
                mode_changed: false,
                stream_aborted: true,
            },
        ] {
            let mut state = answer_test_state();
            state.verbose = true;
            state.apply_event(AgentEvent::TextDelta("Discarded answer\n\nTail".into()));
            state.apply_event(AgentEvent::ThinkingDelta("Committed thought\n".into()));
            state.apply_event(AgentEvent::ThinkingBlockComplete(
                "Committed thought\n".into(),
            ));
            state.apply_event(AgentEvent::ThinkingPreviewCommitted);
            state.apply_event(event);
            let rows = state
                .pending_insert
                .iter()
                .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
                .collect::<Vec<_>>();
            assert_eq!(
                rows.iter()
                    .filter(|row| row.contains("Committed thought"))
                    .count(),
                1,
                "{rows:?}"
            );
            assert!(
                !rows.iter().any(|row| row.contains("Discarded answer")),
                "{rows:?}"
            );
            assert!(state.provisional_thinking.is_empty());
        }
    }

    #[test]
    fn answer_handoff_audit_committed_deferred_completion_respects_hidden_state() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
        state.apply_event(AgentEvent::ThinkingDelta("Deferred thought\n".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Deferred thought\n".into(),
        ));
        state.apply_event(AgentEvent::ThinkingPreviewCommitted);
        state.verbose = false;
        state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
        state.verbose = true;
        state.apply_event(AgentEvent::TextBlockComplete("Later answer".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert!(
            !rows.iter().any(|row| row.contains("Deferred thought")),
            "{rows:?}"
        );
        assert!(state.provisional_thinking.is_empty());
    }

    #[test]
    fn answer_handoff_audit_same_logical_line_across_many_cards_stays_once_before_first() {
        let mut state = answer_test_state();
        state.verbose = true;
        let mut raw = String::new();
        for index in 0..6 {
            let delta = format!("segment{index} ");
            raw.push_str(&delta);
            state.apply_event(AgentEvent::ThinkingDelta(delta));
            state.apply_event(AgentEvent::TextBlockComplete(format!("Answer{index}")));
            for visible in [false, true] {
                state.verbose = visible;
                state.sync_active_thinking_visibility();
            }
        }
        state.apply_event(AgentEvent::ThinkingBlockComplete(raw.clone()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_eq!(
            rows.iter().filter(|row| row.contains("segment0")).count(),
            1,
            "{rows:?}"
        );
        let thought = rows
            .iter()
            .position(|row| row.contains("segment0"))
            .unwrap();
        let answer = rows.iter().position(|row| row.contains("┌─ dext")).unwrap();
        assert!(thought < answer, "{rows:?}");
        assert!(rows.iter().any(|row| row.contains("segment5")), "{rows:?}");
        let active = &state.provisional_thinking[0];
        assert_eq!(active.handoff.as_ref().unwrap().boundaries.len(), 1);
    }

    #[test]
    fn answer_handoff_audit_deferred_completed_privacy_switch_does_not_disclose_protocol() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
        let raw = "Before <tool_call>private payload</tool_call> After\n";
        state.apply_event(AgentEvent::ThinkingDelta(raw.into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(raw.into()));
        state.context_mode = ContextMode::Frugal;
        state.sync_active_thinking_visibility();
        state.sync_answer_visibility();
        state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert!(
            !rows.iter().any(|row| row.contains("private payload")),
            "{rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("Before"))
                && rows.iter().any(|row| row.contains("After")),
            "{rows:?}"
        );
    }

    #[test]
    fn answer_handoff_audit_normal_corrected_thinking_deferred_with_contiguous_card() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.transcript_rendered_width = 80;
        state.apply_event(AgentEvent::ThinkingDelta("Before\n\nEarly".into()));
        state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
        state.apply_event(AgentEvent::ThinkingDelta("\n\nLate".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Updated\n\nChanged\n\nDeferred".into(),
        ));
        state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert_eq!(rows.iter().filter(|row| row.contains("Updated")).count(), 1);
        assert_eq!(rows.iter().filter(|row| row.contains("Changed")).count(), 1);
        let closing = rows.iter().position(|row| row == "└").unwrap();
        assert!(
            rows.iter()
                .position(|row| row.contains("Deferred"))
                .unwrap()
                > closing
        );
    }

    #[test]
    fn answer_handoff_audit_deferred_privacy_refresh_preserves_handed_prefix_and_committed_units() {
        for committed in [false, true] {
            let mut state = answer_test_state();
            state.verbose = true;
            let initial = "Before <tool_call>secret1</tool_call> Safe1";
            let late = "\n\nLate <tool_call>secret2</tool_call> Safe2\n";
            state.apply_event(AgentEvent::ThinkingDelta(initial.into()));
            state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
            state.apply_event(AgentEvent::ThinkingDelta(late.into()));
            state.apply_event(AgentEvent::ThinkingBlockComplete(format!(
                "{initial}{late}"
            )));
            if committed {
                state.apply_event(AgentEvent::ThinkingPreviewCommitted);
            }
            state.context_mode = ContextMode::Frugal;
            state.sync_active_thinking_visibility();
            state.sync_answer_visibility();
            state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
            let rows = state
                .pending_insert
                .iter()
                .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
                .collect::<Vec<_>>();
            assert_answer_card_uninterrupted(&rows);
            assert!(!rows.iter().any(|row| row.contains("secret")), "{rows:?}");
            let opening = rows.iter().position(|row| row.contains("┌─ dext")).unwrap();
            let closing = rows.iter().position(|row| row == "└").unwrap();
            assert!(
                rows.iter().position(|row| row.contains("Safe1")).unwrap() < opening,
                "{rows:?}"
            );
            assert!(
                rows.iter().position(|row| row.contains("Safe2")).unwrap() > closing,
                "{rows:?}"
            );
            assert!(
                state
                    .provisional_thinking
                    .iter()
                    .all(|thinking| thinking.deferred_source.is_none())
            );
        }
    }

    #[test]
    fn answer_handoff_audit_deferred_source_budget_has_explicit_safe_fallback() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
        let raw = format!(
            "{}\n",
            "private".repeat(DEFERRED_THINKING_SOURCE_CAP / 7 + 1)
        );
        state.apply_event(AgentEvent::ThinkingBlockComplete(raw));
        assert!(state.provisional_thinking[0].deferred_source.is_none());
        state.context_mode = ContextMode::Frugal;
        state.sync_active_thinking_visibility();
        state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("display source limit"))
                .count(),
            1,
            "{rows:?}"
        );
        assert!(!rows.iter().any(|row| row.contains("private")));
    }

    #[test]
    fn answer_handoff_audit_deferred_source_budget_is_aggregate_and_released_after_flush() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
        for _ in 0..2 {
            state.apply_event(AgentEvent::ThinkingBlockComplete(format!(
                "{}\n",
                "x".repeat(DEFERRED_THINKING_SOURCE_CAP / 2)
            )));
        }
        let retained = state
            .provisional_thinking
            .iter()
            .filter_map(|thinking| thinking.deferred_source.as_ref())
            .map(String::len)
            .sum::<usize>();
        assert!(retained <= DEFERRED_THINKING_SOURCE_CAP);
        assert!(state.provisional_thinking.iter().any(|thinking| {
            thinking
                .units
                .iter()
                .any(|unit| unit.text == DEFERRED_THINKING_OMITTED)
        }));
        state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
        assert!(
            state
                .provisional_thinking
                .iter()
                .all(|thinking| thinking.deferred_source.is_none())
        );
    }

    #[test]
    fn answer_handoff_audit_event_order_permutations_preserve_thoughts_and_single_card() {
        for first_completion in [true, false] {
            for commit_at in 0..=3 {
                for location in 0..3 {
                    let mut state = answer_test_state();
                    state.verbose = true;
                    state.transcript_rendered_width = 80;
                    state.apply_event(AgentEvent::ThinkingDelta("Before\n\nPending".into()));
                    state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
                    state.apply_event(AgentEvent::ThinkingDelta("\n\nAfter\n".into()));
                    match location {
                        1 => state.transcript.append(&mut state.pending_insert),
                        2 => state
                            .prepared_insert_retry
                            .append(&mut state.pending_insert),
                        _ => {}
                    }
                    let events = if first_completion {
                        [
                            AgentEvent::ThinkingBlockComplete(
                                "Before\n\nPending\n\nAfter\n".into(),
                            ),
                            AgentEvent::TextBlockComplete("Answer\n\nTail".into()),
                        ]
                    } else {
                        [
                            AgentEvent::TextBlockComplete("Answer\n\nTail".into()),
                            AgentEvent::ThinkingBlockComplete(
                                "Before\n\nPending\n\nAfter\n".into(),
                            ),
                        ]
                    };
                    if commit_at == 0 {
                        state.apply_event(AgentEvent::ThinkingPreviewCommitted);
                    }
                    state.apply_event(events[0].clone());
                    if commit_at == 1 {
                        state.apply_event(AgentEvent::ThinkingPreviewCommitted);
                    }
                    state.apply_event(events[1].clone());
                    if commit_at == 2 {
                        state.apply_event(AgentEvent::ThinkingPreviewCommitted);
                    }
                    let rows = state
                        .transcript
                        .iter()
                        .chain(&state.prepared_insert_retry)
                        .chain(&state.pending_insert)
                        .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
                        .collect::<Vec<_>>();
                    assert_answer_card_uninterrupted(&rows);
                    for marker in ["Before", "Pending", "After", "Answer", "Tail"] {
                        assert_eq!(
                            rows.iter().filter(|row| row.contains(marker)).count(),
                            1,
                            "{first_completion}/{commit_at}/{location}: {rows:?}"
                        );
                    }
                    let opening = rows.iter().position(|row| row.contains("┌─ dext")).unwrap();
                    let closing = rows.iter().position(|row| row == "└").unwrap();
                    assert!(rows.iter().position(|row| row.contains("Pending")).unwrap() < opening);
                    assert!(rows.iter().position(|row| row.contains("After")).unwrap() > closing);
                }
            }
        }
    }

    #[test]
    fn answer_handoff_audit_whitespace_trailer_preserves_actual_history_and_replay() {
        use ratatui::backend::TestBackend;
        for width in [60, 100, 160] {
            let mut terminal = Terminal::with_options(
                ReplayBackend::new(TestBackend::new(width, 28)),
                TerminalOptions {
                    viewport: Viewport::Inline(VIEWPORT_HEIGHT),
                },
            )
            .unwrap();
            let mut state = answer_test_state();
            state.apply_event(AgentEvent::TextBlockComplete(
                "Completed answer survives".into(),
            ));
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            state.apply_event(AgentEvent::TextDelta(" \n\n".into()));
            state.apply_event(AgentEvent::TurnEnd {
                failed: true,
                usage: Usage::default(),
            });
            state.set_answer_width(width);
            if state.transcript_needs_rebuild {
                rebuild_transcript_from_origin(&mut terminal, &mut state, width).unwrap();
            }
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            for replay in [false, true] {
                if replay {
                    rebuild_transcript_from_origin(&mut terminal, &mut state, width).unwrap();
                }
                let rows = [
                    terminal.backend().inner.scrollback(),
                    terminal.backend().inner.buffer(),
                ]
                .into_iter()
                .flat_map(|buffer| buffer_to_lines(buffer, buffer.area))
                .map(|row| rendered_line_text(&row).trim_end().to_string())
                .collect::<Vec<_>>();
                assert_eq!(
                    rows.iter()
                        .filter(|row| row.contains("Completed answer survives"))
                        .count(),
                    1,
                    "{rows:?}"
                );
                assert_answer_card_uninterrupted(&rows);
            }
        }
    }

    #[test]
    fn answer_handoff_audit_privacy_refresh_matches_native_history_before_resize() {
        use ratatui::backend::TestBackend;
        for width in [60, 100, 160] {
            let mut terminal = Terminal::with_options(
                ReplayBackend::new(TestBackend::new(width, 28)),
                TerminalOptions {
                    viewport: Viewport::Inline(VIEWPORT_HEIGHT),
                },
            )
            .unwrap();
            let mut state = answer_test_state();
            state.verbose = true;
            state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
            state.set_answer_width(width);
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            let raw = "Before <tool_call>private payload</tool_call> After\n";
            state.apply_event(AgentEvent::ThinkingDelta(raw.into()));
            state.apply_event(AgentEvent::ThinkingBlockComplete(raw.into()));
            state.apply_event(AgentEvent::ThinkingPreviewCommitted);
            state.context_mode = ContextMode::Frugal;
            state.sync_active_thinking_visibility();
            state.sync_answer_visibility();
            state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
            state.set_answer_width(width);
            if state.transcript_needs_rebuild {
                rebuild_transcript_from_origin(&mut terminal, &mut state, width).unwrap();
            }
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            let mut rows = [
                terminal.backend().inner.scrollback(),
                terminal.backend().inner.buffer(),
            ]
            .into_iter()
            .flat_map(|buffer| buffer_to_lines(buffer, buffer.area))
            .map(|row| rendered_line_text(&row).trim_end().to_string())
            .collect::<Vec<_>>();
            while rows.last().is_some_and(|row| row.is_empty()) {
                rows.pop();
            }
            assert_answer_card_uninterrupted(&rows);
            assert!(
                !rows.iter().any(|row| row.contains("private payload")),
                "{rows:?}"
            );
            assert_eq!(
                rows.iter().filter(|row| row.contains("After")).count(),
                1,
                "{rows:?}"
            );
            let expected = state
                .transcript
                .iter()
                .flat_map(|line| line_to_text(line, width - 1).lines)
                .map(|row| rendered_line_text(&row).trim_end().to_string())
                .collect::<Vec<_>>();
            assert_eq!(rows, expected);
            assert!(state.provisional_thinking.is_empty());
        }
    }

    #[test]
    fn answer_handoff_audit_deferred_privacy_mode_roundtrip_preserves_all_units() {
        let mut state = answer_test_state();
        state.verbose = true;
        let first = "Before <tool_call>private1</tool_call> After1";
        let late = "\n\nLate <tool_call>private2</tool_call> After2\n";
        state.apply_event(AgentEvent::ThinkingDelta(first.into()));
        state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
        state.apply_event(AgentEvent::ThinkingDelta(late.into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(format!("{first}{late}")));
        for mode in [
            ContextMode::Frugal,
            ContextMode::Standard,
            ContextMode::Frugal,
        ] {
            state.context_mode = mode;
            state.sync_active_thinking_visibility();
            state.sync_answer_visibility();
        }
        state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        for marker in ["Before", "After1", "Late", "After2"] {
            assert_eq!(
                rows.iter().filter(|row| row.contains(marker)).count(),
                1,
                "{rows:?}"
            );
        }
        assert!(!rows.iter().any(|row| row.contains("private")), "{rows:?}");
        assert!(
            state
                .provisional_thinking
                .iter()
                .all(|thinking| thinking.deferred_source.is_none())
        );
    }

    #[test]
    fn answer_handoff_audit_display_omission_preserves_handed_prefix_at_source_budget() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Handed prefix".into()));
        state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(format!(
            "Handed prefix\n{}",
            "x".repeat(DEFERRED_THINKING_SOURCE_CAP + 1)
        )));
        state.context_mode = ContextMode::Frugal;
        state.sync_active_thinking_visibility();
        state.apply_event(AgentEvent::TextBlockComplete("Answer\n\nTail".into()));
        let rows = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 79)))
            .collect::<Vec<_>>();
        assert_answer_card_uninterrupted(&rows);
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("Handed prefix"))
                .count(),
            1,
            "{rows:?}"
        );
        assert_eq!(
            rows.iter()
                .filter(|row| row.contains("display source limit"))
                .count(),
            1,
            "{rows:?}"
        );
        assert!(
            rows.iter()
                .position(|row| row.contains("Handed prefix"))
                .unwrap()
                < rows.iter().position(|row| row.contains("┌─ dext")).unwrap()
        );
    }

    #[test]
    fn answer_handoff_audit_committed_whitespace_trailer_cleanup_keeps_context_estimate() {
        let mut state = answer_test_state();
        state.history_chars = 100;
        state.apply_event(AgentEvent::TextDelta("Kept answer".into()));
        state.apply_event(AgentEvent::TextBlockComplete("Kept answer".into()));
        state.apply_event(AgentEvent::ThinkingPreviewCommitted);
        let before = state.history_chars;
        state.apply_event(AgentEvent::TextDelta(" \n\n".into()));
        state.apply_event(AgentEvent::TurnEnd {
            failed: false,
            usage: Usage::default(),
        });
        assert_eq!(state.history_chars, before + 3);
        assert_eq!(answer_parts(&state), "Kept answer");
    }

    #[test]
    fn answer_handoff_audit_deferred_completed_source_releases_after_retry_or_turn_boundary() {
        for event in [
            AgentEvent::HttpRetry {
                attempt: 1,
                wait_secs: 1,
                reason: "test".into(),
            },
            AgentEvent::TurnEnd {
                failed: true,
                usage: Usage::default(),
            },
            AgentEvent::TurnStart,
            AgentEvent::Interrupted,
        ] {
            let mut state = answer_test_state();
            state.verbose = true;
            state.apply_event(AgentEvent::TextDelta("Answer\n\nTail".into()));
            state.apply_event(AgentEvent::ThinkingBlockComplete(
                "Deferred thought\n".into(),
            ));
            assert!(state.provisional_thinking[0].deferred_source.is_some());
            state.apply_event(event);
            assert!(
                state
                    .provisional_thinking
                    .iter()
                    .all(|thinking| thinking.deferred_source.is_none())
            );
            assert!(state.active_answer.is_none());
        }
    }

    #[test]
    fn provider_diagnostics_keep_logical_newlines() {
        let diagnostic =
            "HTTP 503: remote connection failure\nProvider retry budget exhausted after 6 attempts";
        for (item, marker) in [
            (Line_::Error(diagnostic.into()), "✗ "),
            (Line_::Warn(diagnostic.into()), "⚠ "),
        ] {
            for width in [20, 80, 160] {
                let text = line_to_text(&item, width);
                assert_eq!(text.lines.len(), 2);
                assert_eq!(
                    rendered_line_text(&text.lines[0]),
                    format!("{marker}HTTP 503: remote connection failure")
                );
                assert_eq!(
                    rendered_line_text(&text.lines[1]),
                    "  Provider retry budget exhausted after 6 attempts"
                );
                assert!(
                    text.lines
                        .iter()
                        .all(|line| !rendered_line_text(line).contains('\n'))
                );
            }
        }
    }

    #[test]
    fn stream_recovery_commits_labeled_partial_before_retry_and_next_answer() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Unaccepted thought".into()));
        state.apply_event(AgentEvent::TextDelta("Partial draft".into()));
        state.apply_event(AgentEvent::ThinkingPreviewDiscarded);
        let partial = "Partial draft\n\n[stream interrupted; incomplete response]";
        state.apply_event(AgentEvent::TextBlockComplete(partial.into()));
        state.apply_event(AgentEvent::ThinkingPreviewCommitted);
        state.apply_event(AgentEvent::HttpRetry {
            attempt: 1,
            wait_secs: 1,
            reason: "transient stream error".into(),
        });
        state.apply_event(AgentEvent::ThinkingPreviewDiscarded);
        assert_eq!(answer_parts(&state), partial);
        state.apply_event(AgentEvent::TextDelta("Recovered.".into()));
        state.apply_event(AgentEvent::TextBlockComplete("Recovered.".into()));
        state.apply_event(AgentEvent::ThinkingPreviewCommitted);
        let answer = answer_parts(&state);
        assert_eq!(answer.matches("Partial draft").count(), 1);
        assert_eq!(
            answer
                .matches("[stream interrupted; incomplete response]")
                .count(),
            1
        );
        assert_eq!(answer.matches("Recovered.").count(), 1);
    }

    #[test]
    fn stream_recovery_retains_completed_blocks_without_reemitting_them() {
        for with_tail in [false, true] {
            let mut state = answer_test_state();
            for text in ["First completed block", "Second completed block"] {
                state.apply_event(AgentEvent::TextDelta(text.into()));
                state.apply_event(AgentEvent::TextBlockComplete(text.into()));
            }
            if with_tail {
                state.apply_event(AgentEvent::TextDelta("Open tail".into()));
            }
            state.apply_event(AgentEvent::ThinkingPreviewDiscarded);
            state.apply_event(AgentEvent::TextBlockComplete(if with_tail {
                "Open tail\n\n[stream interrupted; incomplete response]".into()
            } else {
                "[stream interrupted; incomplete response]".into()
            }));
            state.apply_event(AgentEvent::ThinkingPreviewCommitted);
            state.apply_event(AgentEvent::HttpRetry {
                attempt: 1,
                wait_secs: 1,
                reason: "transient stream error".into(),
            });
            state.apply_event(AgentEvent::ThinkingPreviewDiscarded);
            let answer = answer_parts(&state);
            assert_eq!(answer.matches("First completed block").count(), 1);
            assert_eq!(answer.matches("Second completed block").count(), 1);
            assert_eq!(answer.matches("Open tail").count(), usize::from(with_tail));
            assert_eq!(
                answer
                    .matches("[stream interrupted; incomplete response]")
                    .count(),
                1
            );
        }
    }

    #[test]
    fn answer_consolidation_preserves_intervening_history_order() {
        let mut state = answer_test_state();
        state.transcript_rendered_width = 42;
        let source = "ordinary prose words ".repeat(80);
        state.apply_event(AgentEvent::TextDelta(source.clone()));
        state.set_answer_width(42);
        state.transcript.append(&mut state.pending_insert);
        state.queue(Line_::Warn("intervening warning".into()));
        state.apply_event(AgentEvent::TextBlockComplete(source.clone()));
        state.set_answer_width(80);
        let lines = state
            .transcript
            .iter()
            .chain(&state.pending_insert)
            .collect::<Vec<_>>();
        let warning = lines
            .iter()
            .position(|line| matches!(line, Line_::Warn(_)))
            .unwrap();
        let answer = lines
            .iter()
            .position(|line| matches!(line, Line_::AnswerPart { .. }))
            .unwrap();
        assert!(warning < answer);
        assert_eq!(answer_parts(&state), source);
    }

    #[test]
    fn answer_progressive_snapshots_coalesce_in_history() {
        let mut state = answer_test_state();
        state.transcript_rendered_width = 42;
        for _ in 0..30 {
            state.apply_event(AgentEvent::TextDelta("ordinary prose words ".repeat(3)));
            state.set_answer_width(42);
            state.transcript.append(&mut state.pending_insert);
            state.transcript =
                consolidate_progressive_answer_parts(std::mem::take(&mut state.transcript));
        }
        assert_eq!(
            state
                .transcript
                .iter()
                .filter(|line| matches!(line, Line_::AnswerPart { .. }))
                .count(),
            1
        );
        let active = state.active_answer.as_ref().unwrap();
        assert!(active.started);
        assert!(!active.progressive_rows.is_empty());
    }

    #[test]
    fn answer_live_tail_rasterizes_only_the_bounded_suffix() {
        let text = Text::from(
            (0..10_000)
                .map(|i| Line::raw(format!("row {i}")))
                .collect::<Vec<_>>(),
        );
        let rows = collect_wrapped_tail(&text, 8, 0, 7);
        assert_eq!(rows.len(), 8);
        assert!(rendered_line_text(rows.last().unwrap()).contains("9999"));
        assert!(rendered_line_text(&rows[0]).contains('…'));
    }

    #[test]
    fn answer_rendered_history_and_live_tail_match_one_markdown_surface() {
        for width in [60, 100, 160] {
            let mut state = answer_test_state();
            state.transcript_rendered_width = width;
            let source = format!(
                "# Review\n\nFirst paragraph.\n\n{}",
                "The second paragraph continues across the available terminal columns. ".repeat(8)
            );
            for delta in source.as_bytes().chunks(17) {
                state.apply_event(AgentEvent::TextDelta(
                    String::from_utf8(delta.to_vec()).unwrap(),
                ));
                state.set_answer_width(width);
                state.transcript.append(&mut state.pending_insert);
                state.transcript =
                    consolidate_progressive_answer_parts(std::mem::take(&mut state.transcript));
            }
            let render_width = transcript_render_width(width);
            let mut actual = state
                .transcript
                .iter()
                .flat_map(|line| flatten_lines(&line_to_text(line, render_width)))
                .collect::<Vec<_>>();
            actual.extend(
                live_indicator_detail(&state, render_width)
                    .iter()
                    .map(rendered_line_text),
            );
            let mut expected = Vec::new();
            push_answer_part(&mut expected, &source, true, false, false, render_width);
            let expected = expected.iter().map(rendered_line_text).collect::<Vec<_>>();
            assert_eq!(actual, expected, "history/live seam at width {width}");
            let screen = draw_to_lines(width, VIEWPORT_HEIGHT, &mut state);
            assert!(
                screen[state.live_indicator_top_padding].contains("Responding"),
                "{screen:?}"
            );
            assert_eq!(
                state.live_indicator_top_padding + state.live_indicator_lines,
                state.transcript_area.height as usize
            );
        }
    }

    #[test]
    fn answer_cosmetic_flow_starts_below_status_and_seals_into_history() {
        use ratatui::backend::TestBackend;
        for width in [20, 60, 100, 160] {
            for height in [6, 10, 28] {
                let mut terminal = Terminal::with_options(
                    TestBackend::new(width, height),
                    TerminalOptions {
                        viewport: Viewport::Inline(VIEWPORT_HEIGHT),
                    },
                )
                .unwrap();
                let mut state = answer_test_state();
                state.input = "draft".into();
                state.cursor = state.input.len();
                let mut source = String::new();
                for (delta, marker) in [
                    ("live-first", "live-first"),
                    ("\n\nlive-next", "live-next"),
                    ("\n\nlive-last", "live-last"),
                ] {
                    source.push_str(delta);
                    state.apply_event(AgentEvent::TextDelta(delta.into()));
                    state.set_answer_width(width);
                    flush_pending_insert(&mut terminal, &mut state, width).unwrap();
                    terminal.draw(|frame| draw(frame, &mut state)).unwrap();
                    let rows = buffer_to_lines(
                        terminal.backend().buffer(),
                        Rect::new(0, 0, width, height),
                    )
                    .iter()
                    .map(rendered_line_text)
                    .collect::<Vec<_>>();
                    let status = rows
                        .iter()
                        .position(|row| row.contains("Respon"))
                        .unwrap_or_else(|| {
                            panic!("missing activity at {width}x{height}: {rows:?}")
                        });
                    let live = rows
                        .iter()
                        .position(|row| row.contains(marker))
                        .unwrap_or_else(|| panic!("missing tail at {width}x{height}: {rows:?}"));
                    assert!(status < live, "{width}x{height}: {rows:?}");
                    assert_eq!(live + 1, state.input_area.top() as usize, "{rows:?}");
                    assert_eq!(state.input, "draft");
                    assert!(!state.transcript_needs_rebuild);
                    if marker != "live-first" {
                        let history = state
                            .transcript
                            .iter()
                            .flat_map(|item| flatten_lines(&line_to_text(item, width - 1)))
                            .collect::<Vec<_>>()
                            .join("\n");
                        assert_eq!(history.matches("live-first").count(), 1, "{history}");
                        assert!(!history.contains(marker), "{history}");
                        assert!(!history.contains("Responding"), "{history}");
                    }
                }
                state.apply_event(AgentEvent::TextBlockComplete(source));
                assert!(!state.transcript_needs_rebuild);
                flush_pending_insert(&mut terminal, &mut state, width).unwrap();
                state.agent_busy = false;
                terminal.draw(|frame| draw(frame, &mut state)).unwrap();
                let backend = terminal.backend();
                let rendered = [backend.scrollback(), backend.buffer()]
                    .into_iter()
                    .flat_map(|buffer| buffer_to_lines(buffer, buffer.area))
                    .map(|line| rendered_line_text(&line))
                    .collect::<Vec<_>>()
                    .join("\n");
                for marker in ["live-first", "live-next", "live-last", "┌─ dext"] {
                    assert_eq!(rendered.matches(marker).count(), 1, "{rendered}");
                }
                assert!(!rendered.contains("Responding"), "{rendered}");
                assert_eq!(state.input, "draft");
            }
        }
    }

    #[test]
    fn live_activity_review_keeps_thinking_and_tool_status_in_short_panes() {
        for tool in [false, true] {
            for height in [5, 6, 10, 20] {
                let mut state = answer_test_state();
                state.verbose = true;
                if tool {
                    state.apply_event(AgentEvent::ToolCallStart {
                        call_id: "review-tool".into(),
                        name: "bash".into(),
                        summary: "newest-detail".into(),
                    });
                } else {
                    state.apply_event(AgentEvent::ThinkingDelta(format!(
                        "{}newest-detail",
                        "earlier thought ".repeat(25)
                    )));
                }
                let rows = draw_to_lines(60, height, &mut state);
                let live = &rows
                    [state.transcript_area.top() as usize..state.transcript_area.bottom() as usize];
                let activity = live
                    .iter()
                    .position(|row| row.contains(if tool { "Running bash" } else { "Thinking" }))
                    .unwrap_or_else(|| panic!("missing status at height {height}: {rows:?}"));
                if height > 5 {
                    let detail = live
                        .iter()
                        .position(|row| row.contains("newest-detail"))
                        .unwrap();
                    assert!(activity < detail, "{rows:?}");
                }
                assert!(
                    state.live_indicator_line_layout.unwrap().1
                        <= state.transcript_area.height as usize
                );
            }
        }
    }

    #[test]
    fn live_activity_review_sanitizes_and_bounds_non_answer_status() {
        for width in 1..=80 {
            let mut state = answer_test_state();
            state.apply_event(AgentEvent::ToolCallStart {
                call_id: "review-tool".into(),
                name: "界tool\nspoofed\t\x1b[31mred".repeat(8),
                summary: "running".into(),
            });
            state.live_tools[0].started = Some(Instant::now() - Duration::from_secs(65));
            let live = transcript_live_indicator_text(&state, width).unwrap();
            let activity = live.lines.first().unwrap();
            assert!(
                activity.width() <= width as usize,
                "width {width}: {activity:?}"
            );
            assert!(!rendered_line_text(activity).contains(['\n', '\r', '\t', '\x1b']));
            assert_eq!(
                collect_wrapped_lines(&Text::from(activity.clone()), width).len(),
                1
            );
        }
    }

    #[test]
    fn live_activity_review_reserves_slash_rows_for_thinking_and_tools() {
        for tool in [false, true] {
            let mut state = answer_test_state();
            state.verbose = true;
            state.input = "/compact 13".into();
            state.cursor = state.input.len();
            if tool {
                state.apply_event(AgentEvent::ToolCallStart {
                    call_id: "review-tool".into(),
                    name: "bash".into(),
                    summary: "live-detail".into(),
                });
            } else {
                state.apply_event(AgentEvent::ThinkingDelta("live-detail".into()));
            }
            let rows = draw_to_lines(80, 20, &mut state);
            let activity = rows
                .iter()
                .position(|row| row.contains(if tool { "Running bash" } else { "Thinking" }))
                .unwrap();
            let detail = rows
                .iter()
                .position(|row| row.contains("live-detail"))
                .unwrap();
            let popup = rows
                .iter()
                .position(|row| row.contains("Tab accept"))
                .unwrap();
            assert!(activity < detail && detail < popup, "{rows:?}");
            assert_eq!(detail + 1, popup, "{rows:?}");
        }
    }

    #[test]
    fn live_activity_review_popup_never_overlays_composer() {
        let completions = slash_completions("/");
        for y in [0, 10] {
            for height in 3..=20 {
                let area = Rect::new(0, y, 80, height);
                let state = answer_test_state();
                let input_area = compute_layout(area, &state).input_area;
                let available = input_area.top().saturating_sub(area.top());
                let popup = slash_popup_layout(area, input_area, &completions);
                if available < 3 {
                    assert!(
                        popup.is_none(),
                        "popup overlaps composer at height {height}"
                    );
                } else {
                    let popup = popup.unwrap();
                    assert!(popup.rect.bottom() <= input_area.top(), "height {height}");
                    assert_eq!(popup.visible_count + 2, popup.rect.height as usize);
                }
            }
        }
    }

    #[test]
    fn answer_cosmetic_layout_keeps_composer_and_footer_bottom_anchored() {
        use ratatui::backend::TestBackend;
        for width in [20, 60, 100, 160] {
            for height in [6, 10, 20] {
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                let mut state = answer_test_state();
                state.input = "editable draft".into();
                state.cursor = state.input.len();
                let area = Rect::new(0, 0, width, height);
                let baseline = compute_layout(area, &state);
                for delta in ["Live response", ".\n\n", "Tail", "\n\n"] {
                    state.apply_event(AgentEvent::TextDelta(delta.into()));
                    state.set_answer_width(width);
                    flush_pending_insert(&mut terminal, &mut state, width).unwrap();
                    terminal.draw(|frame| draw(frame, &mut state)).unwrap();
                    assert_eq!(state.input_area, baseline.input_area);
                    assert_eq!(state.transcript_area, baseline.transcript_area);
                    assert_eq!(state.input_area.bottom(), baseline.status_area.top());
                    assert_eq!(baseline.status_area.bottom(), area.bottom());
                    let buffer = terminal.backend().buffer();
                    let footer = (0..width)
                        .map(|x| buffer[(x, baseline.status_area.top())].symbol())
                        .collect::<String>();
                    assert!(!footer.contains("Responding"), "{footer}");
                    let live = (baseline.transcript_area.top()..baseline.transcript_area.bottom())
                        .flat_map(|y| (0..width).map(move |x| buffer[(x, y)].symbol()))
                        .collect::<String>();
                    assert!(live.contains("Respon") && live.contains("  ·  "), "{live}");
                    assert_eq!(
                        state.live_indicator_top_padding + state.live_indicator_lines,
                        state.transcript_area.height as usize
                    );
                    assert_eq!(state.input, "editable draft");
                }
            }
        }
    }

    #[test]
    fn answer_cosmetic_layout_preserves_thinking_status_first_and_bottom_alignment() {
        let mut state = answer_test_state();
        state.verbose = true;
        state.apply_event(AgentEvent::ThinkingDelta("Unfinished thought".into()));
        let area = Rect::new(0, 0, 80, 20);
        let baseline = compute_layout(area, &state);
        let text = transcript_live_indicator_text(&state, 79).unwrap();
        let rows = flatten_lines(&text);
        assert!(rows[0].contains("Thinking"), "{rows:?}");
        assert!(rows[1].contains("Unfinished thought"), "{rows:?}");
        let screen = draw_to_lines(80, 20, &mut state);
        assert!(state.live_indicator_top_padding > 0);
        assert!(screen[baseline.status_area.top() as usize].contains("test-model"));
        assert!(!screen[baseline.status_area.top() as usize].contains("Thinking"));
    }

    #[test]
    fn answer_cosmetic_layout_keeps_permission_auth_and_overlay_geometry() {
        for mode in [
            "permission",
            "auth",
            "help",
            "todos",
            "inspector",
            "resume",
            "resume-picker",
            "resume-loading",
            "path",
            "slash",
        ] {
            let mut state = answer_test_state();
            state.apply_event(AgentEvent::TextDelta("Live answer".into()));
            match mode {
                "permission" => queue_permission_request(
                    &mut state,
                    "bash".into(),
                    serde_json::json!({"command": "echo fixture"}),
                    std::sync::mpsc::sync_channel(0).0,
                ),
                "auth" => queue_local_auth_secret_request(
                    &mut state,
                    "git".into(),
                    "Fixture credential".into(),
                    std::sync::mpsc::sync_channel(0).0,
                ),
                "help" => state.show_help = true,
                "todos" => state.show_todos = true,
                "inspector" => state.show_inspector = true,
                "resume" => state.resume_request = Some(ResumeRequest::default()),
                "resume-picker" => {
                    state.resume_picker = Some(ResumePicker {
                        choices: Vec::new(),
                        selected: 0,
                        scroll: 0,
                        remaining: None,
                    });
                }
                "resume-loading" => state.resume_loading = true,
                "path" => start_path_picker(&mut state),
                "slash" => state.input = "/compact 13".into(),
                _ => unreachable!(),
            }
            let baseline = compute_layout(Rect::new(0, 0, 160, 20), &state);
            draw_to_lines(160, 20, &mut state);
            assert_eq!(state.input_area, baseline.input_area, "{mode}");
            assert_eq!(state.transcript_area, baseline.transcript_area, "{mode}");
            if matches!(mode, "permission" | "auth") {
                assert!(transcript_live_indicator_text(&state, 80).is_none());
                let footer =
                    flatten_lines(&Text::from(Line::from(status_spans(&state)))).join("\n");
                assert!(!footer.contains("Responding"), "{footer}");
            }
        }
    }

    #[test]
    fn answer_cosmetic_slash_popup_keeps_short_tail_visible_through_resize() {
        use ratatui::backend::TestBackend;
        let mut terminal = Terminal::with_options(
            TestBackend::new(100, 28),
            TerminalOptions {
                viewport: Viewport::Inline(VIEWPORT_HEIGHT),
            },
        )
        .unwrap();
        let mut state = answer_test_state();
        state.input = "/compact 13".into();
        state.cursor = state.input.len();
        state.apply_event(AgentEvent::TextDelta(
            "Stable paragraph.\n\nresize-live-marker".into(),
        ));
        for width in [100, 80, 160] {
            terminal.backend_mut().resize(width, 28);
            state.set_answer_width(width);
            terminal.draw(|frame| draw(frame, &mut state)).unwrap();
            let rows = buffer_to_lines(terminal.backend().buffer(), Rect::new(0, 0, width, 28))
                .iter()
                .map(rendered_line_text)
                .collect::<Vec<_>>();
            let response = rows
                .iter()
                .position(|row| row.contains("resize-live-marker"))
                .unwrap();
            let activity = rows
                .iter()
                .position(|row| row.contains("Responding"))
                .unwrap();
            let popup = rows
                .iter()
                .position(|row| row.contains("Tab accept"))
                .unwrap();
            assert!(activity < response && response < popup, "{rows:?}");
            assert_eq!(response + 1, popup, "{rows:?}");
            assert_eq!(state.input, "/compact 13");
        }
    }

    #[test]
    fn answer_cosmetic_layout_bounds_tiny_terminals_and_preserves_details() {
        for width in [0, 1, 2, 8, 80] {
            for height in [0, 1, 2, 3, 6, 20] {
                let mut state = answer_test_state();
                state.show_status_details = true;
                state.apply_event(AgentEvent::TextDelta("Live response".into()));
                let area = Rect::new(0, 0, width, height);
                let layout = compute_layout(area, &state);
                assert!(layout.transcript_area.bottom() <= area.bottom());
                assert!(layout.input_area.bottom() <= area.bottom());
                assert!(layout.status_area.bottom() <= area.bottom());
                draw_to_lines(width, height, &mut state);
            }
        }
    }

    #[test]
    fn answer_cosmetic_multiline_draft_cursor_stays_in_bounds() {
        use ratatui::backend::TestBackend;
        for width in [20, 60, 100] {
            for height in [6, 10, 20] {
                for source in [
                    "Live response",
                    "Stable paragraph.\n\n",
                    "```rust\nfirst\nsecond\nthird\nfourth\nfifth\nsixth\nseventh\neighth\nlast-row",
                ] {
                    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                    let mut state = answer_test_state();
                    state.show_status_details = true;
                    state.input = format!("{}\nlast draft row", "界 editable draft ".repeat(6));
                    state.cursor = state.input.len();
                    state.apply_event(AgentEvent::TextDelta(source.into()));
                    state.set_answer_width(width);
                    flush_pending_insert(&mut terminal, &mut state, width).unwrap();
                    let area = terminal.get_frame().area();
                    let baseline = compute_layout(area, &state);
                    terminal.draw(|frame| draw(frame, &mut state)).unwrap();
                    assert_eq!(state.transcript_area, baseline.transcript_area);
                    assert_eq!(state.input_area, baseline.input_area);
                    assert_eq!(state.input_area.top(), state.transcript_area.bottom());
                    assert_eq!(state.input_area.height, baseline.input_area.height);
                    let cursor = terminal.get_cursor_position().unwrap();
                    assert!(cursor.x > state.input_area.left());
                    assert!(cursor.x < state.input_area.right() - 1);
                    assert!(cursor.y > state.input_area.top());
                    assert!(cursor.y < state.input_area.bottom() - 1);
                    let buffer = terminal.backend().buffer();
                    let cursor_line = (0..width)
                        .map(|x| buffer[(x, cursor.y)].symbol())
                        .collect::<String>();
                    assert!(cursor_line.contains("last draft row"), "{cursor_line}");
                }
            }
        }
    }

    #[test]
    fn answer_cosmetic_layout_stays_anchored_on_completion_retry_and_interrupt() {
        for event in [
            AgentEvent::TextBlockComplete("Final answer".into()),
            AgentEvent::HttpRetry {
                attempt: 1,
                wait_secs: 1,
                reason: "fixture".into(),
            },
            AgentEvent::Interrupted,
        ] {
            let mut state = answer_test_state();
            state.input = "draft".into();
            state.cursor = state.input.len();
            state.apply_event(AgentEvent::TextDelta("Live answer".into()));
            let baseline = compute_layout(Rect::new(0, 0, 80, 20), &state);
            draw_to_lines(80, 20, &mut state);
            assert_eq!(state.input_area, baseline.input_area);
            state.apply_event(event);
            assert!(state.active_answer.is_none());
            draw_to_lines(80, 20, &mut state);
            assert_eq!(state.input_area, baseline.input_area);
            assert_eq!(state.input, "draft");
        }
    }

    #[test]
    fn runtime_progress_updates_only_the_matching_active_tool() {
        let mut state = answer_test_state();
        let delta = |phase: &str| AgentEvent::ToolOutputDelta {
            call_id: "experiment".into(),
            name: "demo_run".into(),
            stream: "progress".into(),
            text: format!("{phase} · 0.1s\n"),
        };
        state.apply_event(delta("Benchmark"));
        assert!(state.live_tools.is_empty());
        state.apply_event(AgentEvent::ToolCallStart {
            call_id: "experiment".into(),
            name: "demo_run".into(),
            summary: "Measure".into(),
        });
        state.apply_event(delta("Checks"));
        assert_eq!(
            state.live_tools[0]
                .phase
                .as_ref()
                .map(|phase| phase.0.as_str()),
            Some("Checks")
        );
        let detail = live_indicator_detail(&state, 100);
        assert!(detail.iter().any(|line| {
            line.spans
                .iter()
                .any(|span| span.content.contains("Checks · "))
        }));
        state.apply_event(AgentEvent::ToolCallResult {
            call_id: "experiment".into(),
            name: "demo_run".into(),
            ok: true,
            preview: "done".into(),
            content: "done".into(),
        });
        state.apply_event(delta("Saving"));
        assert!(state.live_tools.is_empty());
    }

    #[test]
    fn answer_cosmetic_activity_uses_live_tool_priority_and_elapsed() {
        let mut state = answer_test_state();
        state.apply_event(AgentEvent::TextDelta("Live answer".into()));
        state.apply_event(AgentEvent::ToolCallStart {
            call_id: "fixture-call".into(),
            name: "bash".into(),
            summary: "fixture command".into(),
        });
        state.live_tools[0].started = Some(Instant::now() - Duration::from_secs(5));
        let text = transcript_live_indicator_text(&state, 80).unwrap();
        let live = flatten_lines(&text).join("\n");
        assert!(live.contains("Live answer"), "{live}");
        assert!(live.contains("Running bash  ·  5s"), "{live}");
        let footer = flatten_lines(&Text::from(Line::from(status_spans(&state)))).join("\n");
        assert!(!footer.contains("Running bash"), "{footer}");
    }

    #[test]
    fn answer_cosmetic_activity_keeps_elapsed_visible_with_long_tool_names() {
        for width in [20, 40, 80, 160] {
            let mut state = answer_test_state();
            state.agent_active_elapsed = Duration::from_secs(425);
            state.apply_event(AgentEvent::TextDelta("Live answer".into()));
            state.apply_event(AgentEvent::ToolCallStart {
                call_id: "fixture-call".into(),
                name: "界long_tool_name".repeat(12),
                summary: "fixture command".into(),
            });
            state.live_tools[0].started = Some(Instant::now() - Duration::from_secs(65));
            let screen = draw_to_lines(width, 20, &mut state);
            let live = screen[..state.input_area.top() as usize].join("\n");
            assert!(live.contains("1m 05s"), "width {width}: {live}");
            let footer = &screen[state.input_area.bottom() as usize];
            assert!(!footer.contains("Running"), "width {width}: {footer}");
            assert!(footer.ends_with("7m 05s"), "width {width}: {footer}");
        }
    }

    #[test]
    fn answer_cosmetic_activity_fits_one_row_at_every_narrow_width() {
        for elapsed_secs in [None, Some(0), Some(65), Some(3600), Some(600_000)] {
            for width in 1..=80 {
                let mut state = answer_test_state();
                state.apply_event(AgentEvent::TextDelta("Live answer".into()));
                state.stream_started_at =
                    elapsed_secs.map(|secs| Instant::now() - Duration::from_secs(secs));
                let text = transcript_live_indicator_text(&state, width).unwrap();
                let activity = text.lines.first().unwrap().clone();
                assert!(
                    activity.width() <= width as usize,
                    "width {width}, elapsed {elapsed_secs:?}: {activity:?}"
                );
                assert_eq!(
                    collect_wrapped_lines(&Text::from(activity), width).len(),
                    1,
                    "width {width}, elapsed {elapsed_secs:?}"
                );
                let label = rendered_line_text(text.lines.first().unwrap());
                assert!(label.starts_with(SPINNER_FRAMES[0]), "{label}");
                if let Some(secs) = elapsed_secs {
                    let elapsed = format_elapsed(Duration::from_secs(secs));
                    assert_eq!(
                        label.ends_with(&elapsed),
                        width as usize >= 3 + 1 + 5 + text_width(&elapsed),
                        "width {width}: {label}"
                    );
                }
                if width >= 4 {
                    assert!(label.contains('R') || label.contains('…'), "{label}");
                }
            }
        }
    }

    #[test]
    fn answer_cosmetic_activity_sanitizes_tool_status_to_one_line() {
        let mut state = answer_test_state();
        state.apply_event(AgentEvent::TextDelta("Live answer".into()));
        state.apply_event(AgentEvent::ToolCallStart {
            call_id: "fixture-call".into(),
            name: "fixture\nspoofed\t\x1b[31mred".into(),
            summary: "fixture command".into(),
        });
        let live = transcript_live_indicator_text(&state, 80).unwrap();
        let activity = rendered_line_text(live.lines.first().unwrap());
        assert!(
            activity.contains("Running fixture spoofed red"),
            "{activity}"
        );
        assert!(!activity.contains(['\n', '\r', '\t', '\x1b']), "{activity}");
    }

    #[test]
    fn answer_cosmetic_tail_cap_retains_last_content_row_and_activity() {
        let mut lines = vec![Line::raw("Responding")];
        lines.extend((0..12).map(|i| Line::raw(format!("│ row {i}"))));
        for available in 0..=14 {
            let rows = cap_live_indicator_lines(lines.clone(), available.min(9), "│ …");
            assert_eq!(rows.len(), available.min(9));
            if available > 0 {
                assert_eq!(rendered_line_text(&rows[0]), "Responding");
            }
            if available > 1 {
                assert_eq!(rendered_line_text(rows.last().unwrap()), "│ row 11");
            }
            if available > 2 {
                assert_eq!(rendered_line_text(&rows[1]), "│ …");
            }
        }
    }

    #[test]
    fn mixed_answer_stream_matches_final_render_at_every_width() {
        let source = "# Findings\n\nIntro paragraph.\n\n- First finding with **emphasis**\n- Second finding\n\n```rust\nfn main() {\n    println!(\"ready\");\n}\n```\n\n| Field | Value |\n| --- | --- |\n| State | Ready |\n\n```mermaid\nflowchart LR\nA[Check] --> B[Done]\n```\n\nFinal paragraph.";
        for width in [60, 100, 160] {
            let mut state = answer_test_state();
            state.transcript_rendered_width = width;
            for delta in source.as_bytes().chunks(17) {
                state.apply_event(AgentEvent::TextDelta(
                    String::from_utf8(delta.to_vec()).unwrap(),
                ));
                state.set_answer_width(width);
                state.transcript.append(&mut state.pending_insert);
                state.transcript =
                    consolidate_progressive_answer_parts(std::mem::take(&mut state.transcript));
            }
            state.apply_event(AgentEvent::TextBlockComplete(source.into()));
            let actual = state
                .transcript
                .iter()
                .chain(&state.pending_insert)
                .flat_map(|line| flatten_lines(&line_to_text(line, width - 1)))
                .collect::<Vec<_>>();
            let expected = flatten_lines(&line_to_text(
                &Line_::Assistant {
                    text: source.into(),
                    dim_prefix: false,
                },
                width - 1,
            ));
            assert_eq!(actual, expected, "mixed streaming width {width}");
        }
    }

    #[test]
    fn live_mermaid_waits_without_flashing_source_and_final_fallback_retains_it() {
        let mut state = answer_test_state();
        state.apply_event(AgentEvent::TextDelta(
            "```mermaid\nflowchart LR\nA[Check] --> B[Done]\n".into(),
        ));
        let live = flatten_lines(&transcript_live_indicator_text(&state, 80).unwrap()).join("\n");
        assert!(live.contains("drawing"), "{live}");
        assert!(
            !live.contains("flowchart") && !live.contains("A[Check]"),
            "{live}"
        );
        state.apply_event(AgentEvent::TextDelta("```\n\nNext".into()));
        let history = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 80)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            history.contains('▶') && history.contains("Check"),
            "{history}"
        );
        let final_text = markdown_text("```mermaid\nunsupported family\n```", Style::default(), 80);
        assert!(
            flatten_lines(&final_text)
                .join("\n")
                .contains("unsupported family")
        );
    }

    #[test]
    fn streamed_answer_uses_real_inline_backend_without_duplicate_completion() {
        use ratatui::backend::TestBackend;
        for width in [60, 100, 160] {
            let mut terminal = Terminal::with_options(
                TestBackend::new(width, 28),
                TerminalOptions {
                    viewport: Viewport::Inline(VIEWPORT_HEIGHT),
                },
            )
            .unwrap();
            let mut state = answer_test_state();
            let source = format!(
                "# Result\n\n{}\n\nFinal marker.",
                "One two three four five six seven eight nine ten. ".repeat(12)
            );
            for chunk in source.as_bytes().chunks(31) {
                state.apply_event(AgentEvent::TextDelta(
                    String::from_utf8(chunk.to_vec()).unwrap(),
                ));
                state.set_answer_width(width);
                flush_pending_insert(&mut terminal, &mut state, width).unwrap();
                terminal.draw(|frame| draw(frame, &mut state)).unwrap();
                assert_eq!(state.input_area.top(), state.transcript_area.bottom());
                let frame_area = terminal.get_frame().area();
                let layout = compute_layout(frame_area, &state);
                assert_eq!(layout.input_area.top(), layout.transcript_area.bottom());
                let buffer = terminal.backend().buffer();
                let footer = (layout.status_area.left()..layout.status_area.right())
                    .map(|x| buffer[(x, layout.status_area.top())].symbol())
                    .collect::<String>();
                assert!(!footer.contains("Responding"), "{footer}");
                let tail = (layout.transcript_area.top()..layout.transcript_area.bottom())
                    .map(|y| {
                        (layout.transcript_area.left()..layout.transcript_area.right())
                            .map(|x| buffer[(x, y)].symbol())
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>();
                let status_row = tail
                    .iter()
                    .position(|row| row.contains("Responding"))
                    .unwrap();
                for (row_index, row) in tail.iter().enumerate() {
                    if row.trim_start().starts_with(['│', '┌']) {
                        assert!(status_row < row_index, "{tail:?}");
                    }
                }
                assert!(!tail.last().unwrap().trim().is_empty(), "{tail:?}");
                assert_eq!(state.input_area, layout.input_area);
                assert_eq!(layout.status_area.bottom(), frame_area.bottom());
                assert!(
                    !state.transcript_needs_rebuild,
                    "ordinary streaming rebuilt at {width}"
                );
            }
            state.apply_event(AgentEvent::TextBlockComplete(source.clone()));
            flush_pending_insert(&mut terminal, &mut state, width).unwrap();
            state.agent_busy = false;
            terminal.draw(|frame| draw(frame, &mut state)).unwrap();
            let backend = terminal.backend();
            let rendered = [backend.scrollback(), backend.buffer()]
                .into_iter()
                .flat_map(|buffer| {
                    buffer_to_lines(buffer, buffer.area)
                        .into_iter()
                        .map(|line| rendered_line_text(&line))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(rendered.matches("┌─ dext").count(), 1, "{rendered}");
            assert_eq!(rendered.matches("Final marker.").count(), 1, "{rendered}");
            assert_eq!(answer_parts(&state), source);
        }
    }

    #[test]
    fn wide_tables_use_available_columns_without_fixed_cell_caps() {
        let body = format!(
            "| Item | Details |\n| --- | --- |\n| Test | {} |",
            "readable content ".repeat(7)
        );
        let source = body.lines().collect::<Vec<_>>();
        let (table, _) = parse_markdown_table_block(&source, 0).unwrap();
        let (narrow, _) = table_grid_widths(&table, 60).unwrap();
        let (wide, _) = table_grid_widths(&table, 160).unwrap();
        assert!(wide[1] > 80, "{wide:?}");
        assert!(wide[1] > narrow[1]);
        for width in [60, 100, 160] {
            let text = markdown_text(&body, Style::default(), width);
            assert!(
                flatten_lines(&text)
                    .iter()
                    .all(
                        |row| unicode_width::UnicodeWidthStr::width(row.as_str()) <= width as usize
                    )
            );
        }
    }

    #[test]
    fn answer_stream_hands_stable_markdown_to_history_without_duplicate_cards() {
        let mut state = answer_test_state();
        let first = "First **paragraph**.\n\n";
        state.apply_event(AgentEvent::TextDelta(first.into()));
        state.apply_event(AgentEvent::TextDelta("Second unfinished".into()));
        assert_eq!(answer_parts(&state).trim(), first.trim());
        let live = flatten_lines(&transcript_live_indicator_text(&state, 80).unwrap()).join("\n");
        assert!(live.contains("Second unfinished"), "{live}");
        assert!(!live.contains("First"), "{live}");
        assert!(!live.contains("┌─ dext"), "{live}");
        let full = format!("{first}Second unfinished paragraph.");
        state.apply_event(AgentEvent::TextBlockComplete(full.clone()));
        assert_eq!(answer_parts(&state), full);
        let rendered = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 80)))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(rendered.matches("┌─ dext").count(), 1, "{rendered}");
        assert_eq!(
            rendered.lines().filter(|line| *line == "└").count(),
            1,
            "{rendered}"
        );
        assert!(state.visual_transaction_pending);
    }

    #[test]
    fn answer_stream_holds_tables_lists_and_incomplete_diagrams() {
        let mut state = answer_test_state();
        state.apply_event(AgentEvent::TextDelta(
            "Intro.\n\n| Name | State |\n| --- | --- |\n| A | Ready |\n".into(),
        ));
        assert_eq!(answer_parts(&state).trim(), "Intro.");
        state.apply_event(AgentEvent::TextDelta(
            "| Longer name | Running |\n\n```mermaid\nflowchart LR\nA[Start] --> B[Done]\n".into(),
        ));
        assert!(answer_parts(&state).contains("Longer name"));
        assert!(!answer_parts(&state).contains("mermaid"));
        state.apply_event(AgentEvent::TextDelta("```\n\nAfter diagram".into()));
        assert!(answer_parts(&state).contains("mermaid"));
        let rendered = state
            .pending_insert
            .iter()
            .flat_map(|line| flatten_lines(&line_to_text(line, 100)))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Start"));
        assert!(rendered.contains('▶'), "{rendered}");
        assert!(!rendered.contains("flowchart LR"), "{rendered}");
        assert_eq!(answer_stable_end("- first\n- second\n"), 0);
    }

    #[test]
    fn answer_empty_completion_and_mismatch_remove_pending_retry_and_history() {
        for replacement in ["", "Corrected answer."] {
            let mut state = answer_test_state();
            state.apply_event(AgentEvent::TextDelta("Incorrect.\n\nNext".into()));
            state.transcript.append(&mut state.pending_insert);
            state.apply_event(AgentEvent::TextBlockComplete(replacement.into()));
            assert_eq!(answer_parts(&state), replacement);
            assert!(state.transcript_needs_rebuild);
            assert!(state.active_answer.is_none());
        }
    }

    #[test]
    fn answer_retry_discard_keeps_committed_answers_and_thinking_independent() {
        let mut state = answer_test_state();
        state.apply_event(AgentEvent::TextDelta("Committed.\n\nDone".into()));
        state.apply_event(AgentEvent::TextBlockComplete("Committed.\n\nDone".into()));
        state.commit_answer_preview();
        state.apply_event(AgentEvent::TextDelta("Discard.\n\nTail".into()));
        state.transcript.append(&mut state.pending_insert);
        state.apply_event(AgentEvent::ThinkingDelta("thought\nopen".into()));
        state.apply_event(AgentEvent::HttpRetry {
            attempt: 1,
            wait_secs: 1,
            reason: "test retry".into(),
        });
        assert_eq!(answer_parts(&state), "Committed.\n\nDone");
        assert!(state.active_thinking.is_none());
        assert!(state.streaming_text.is_empty());
        assert!(state.transcript_needs_rebuild);
    }

    #[test]
    fn answer_interrupt_retains_partial_content_and_closes_the_card_once() {
        let mut state = answer_test_state();
        state.apply_event(AgentEvent::TextDelta("Visible.\n\nPartial tail".into()));
        state.apply_event(AgentEvent::Interrupted);
        let parts = answer_parts(&state);
        assert!(parts.contains("Visible."));
        assert!(parts.contains("Partial tail"));
        assert_eq!(parts.matches("preserved partial response").count(), 1);
        assert!(state.active_answer.is_none());
        assert!(!state.agent_busy);
    }

    #[test]
    fn answer_privacy_filter_survives_delta_and_history_boundaries() {
        let mut state = answer_test_state();
        state.context_mode = ContextMode::Frugal;
        for delta in [
            "Before.\n\n<tool_",
            "call>\n{\n\"command\":\"secret operation\"\n",
            "}\n</tool_call>\n\nAfter.\n\nTail",
        ] {
            state.apply_event(AgentEvent::TextDelta(delta.into()));
        }
        let displayed = format!(
            "{}\n{}",
            answer_parts(&state),
            flatten_lines(&transcript_live_indicator_text(&state, 80).unwrap()).join("\n")
        );
        assert!(displayed.contains("Before."));
        assert!(displayed.contains("After."));
        assert!(!displayed.contains("secret operation"), "{displayed}");
        assert!(!displayed.contains("\"command\""), "{displayed}");
    }

    #[test]
    fn answer_partitioning_is_independent_of_provider_delta_boundaries() {
        let full =
            "# Result\n\nFirst paragraph.\n\n```mermaid\nflowchart TD\nA --> B\n```\n\nLast line.";
        for step in [1, 7, 29, full.len()] {
            let mut state = answer_test_state();
            for chunk in full.as_bytes().chunks(step) {
                state.apply_event(AgentEvent::TextDelta(
                    String::from_utf8(chunk.to_vec()).unwrap(),
                ));
            }
            state.apply_event(AgentEvent::TextBlockComplete(full.into()));
            assert_eq!(answer_parts(&state), full, "step {step}");
            assert!(
                !state.transcript_needs_rebuild,
                "unnecessary reconciliation at step {step}"
            );
        }
    }

    #[test]
    fn answer_progressive_rows_finish_once_and_replay_from_canonical_source() {
        let mut state = answer_test_state();
        state.transcript_rendered_width = 42;
        let source = (0..60).map(|i| format!("word{i:02} ")).collect::<String>();
        state.apply_event(AgentEvent::TextDelta(source.clone()));
        state.set_answer_width(42);
        let active = state.active_answer.as_ref().unwrap();
        assert!(!active.progressive_rows.is_empty());
        assert_eq!(active.sealed_bytes, 0);
        state.transcript.append(&mut state.pending_insert);
        let final_source = format!("{source}complete.");
        state.apply_event(AgentEvent::TextBlockComplete(final_source.clone()));
        let rows = state
            .transcript
            .iter()
            .chain(&state.pending_insert)
            .flat_map(|line| flatten_lines(&line_to_text(line, 41)))
            .collect::<Vec<_>>();
        let expected = flatten_lines(&line_to_text(
            &Line_::Assistant {
                text: final_source.clone(),
                dim_prefix: false,
            },
            41,
        ));
        assert_eq!(rows, expected);
        assert!(!state.transcript_needs_rebuild);
        state.transcript.append(&mut state.pending_insert);
        state.canonicalize_completed_answers();
        assert_eq!(answer_parts(&state), final_source);
        assert_eq!(
            state
                .transcript
                .iter()
                .filter(|line| matches!(line, Line_::AnswerPart { .. }))
                .count(),
            1
        );
        for width in [25, 100] {
            let actual = state
                .transcript
                .iter()
                .flat_map(|line| flatten_lines(&line_to_text(line, width)))
                .collect::<Vec<_>>();
            let expected = flatten_lines(&line_to_text(
                &Line_::Assistant {
                    text: final_source.clone(),
                    dim_prefix: false,
                },
                width,
            ));
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn answer_progressive_rows_reconcile_corrections_and_resize_before_flush() {
        for corrected in [false, true] {
            let mut state = answer_test_state();
            state.transcript_rendered_width = 42;
            let source = "the quick brown fox follows the river into the forest ".repeat(12);
            state.apply_event(AgentEvent::TextDelta(source.clone()));
            state.set_answer_width(42);
            state.transcript.append(&mut state.pending_insert);
            let full = if corrected {
                "Corrected authoritative answer.".to_string()
            } else {
                format!("{source}Done.")
            };
            state.apply_event(AgentEvent::TextBlockComplete(full.clone()));
            state.set_answer_width(80);
            assert_eq!(answer_parts(&state), full);
            assert!(state.transcript_needs_rebuild || !corrected);
        }
    }

    #[test]
    fn answer_correction_handles_changed_utf8_boundaries_after_progressive_history() {
        let mut state = answer_test_state();
        state.transcript_rendered_width = 42;
        state.apply_event(AgentEvent::TextDelta(format!(
            "a\n\n{}",
            "prose words ".repeat(80)
        )));
        state.set_answer_width(42);
        let active = state.active_answer.as_ref().unwrap();
        assert!(!active.progressive_rows.is_empty());
        let offset = active.sealed_bytes;
        let replacement = format!("{}é corrected answer", "x".repeat(offset - 1));
        assert!(!replacement.is_char_boundary(offset));
        state.transcript.append(&mut state.pending_insert);
        state.apply_event(AgentEvent::TextBlockComplete(replacement.clone()));
        assert_eq!(answer_parts(&state), replacement);
        assert!(state.transcript_needs_rebuild);
    }

    #[test]
    fn answer_stream_normalizes_crlf_and_bounds_hostile_display_input() {
        let mut state = answer_test_state();
        for delta in ["first\r", "\n\r", "\nsecond"] {
            state.apply_event(AgentEvent::TextDelta(delta.into()));
        }
        assert!(answer_parts(&state).contains("first"));
        let live = flatten_lines(&transcript_live_indicator_text(&state, 80).unwrap()).join("\n");
        assert!(live.contains("second"));
        let mut state = answer_test_state();
        state.context_mode = ContextMode::Frugal;
        state.apply_event(AgentEvent::TextDelta(format!(
            "<tool_call>\n{}\nsecret payload\n</tool_call>\n\nSafe.\n\nTail",
            "x".repeat(THINKING_LINE_DISPLAY_BYTES + 1)
        )));
        let visible = format!(
            "{}\n{}",
            answer_parts(&state),
            state.active_answer.as_ref().unwrap().visible
        );
        assert!(!visible.contains("secret payload"));
        assert!(visible.contains("Safe."));
        state.apply_event(AgentEvent::TextDelta(
            "x\n".repeat(ANSWER_DISPLAY_CAP / 2 + 1),
        ));
        assert!(state.streaming_text.len() <= ANSWER_DISPLAY_CAP);
        assert!(state.active_answer.as_ref().unwrap().exhausted);
        assert!(state.active_answer.as_ref().unwrap().visible.len() <= ANSWER_DISPLAY_CAP + 256);
    }

    #[test]
    fn review_nested_live_mermaid_preserves_surrounding_markdown() {
        for source in [
            "- item\n\n  ```mermaid\n  graph LR\n  A --> B\n",
            "> intro\n>\n> ```mermaid\n> graph LR\n> A --> B\n",
        ] {
            let expected = answer_markdown_text(source, 80);
            let actual = answer_live_markdown_text(source, 80);
            assert_eq!(
                actual, expected,
                "nested Mermaid was not an eligible diagram"
            );
        }
    }

    #[test]
    fn review_supplied_architectures_stream_complete_and_replay_without_source_fallback() {
        let source = format!(
            "# Architecture\n\n```mermaid\n{}\n```\n\n```mermaid\n{}\n```\n\nFinal marker.",
            crate::diagram::COMPONENTS_FIXTURE,
            crate::diagram::DEPLOYMENT_FIXTURE
        );
        for width in [83, 103, 163, 243] {
            let mut state = answer_test_state();
            state.transcript_rendered_width = width;
            for delta in source.as_bytes().chunks(31) {
                state.apply_event(AgentEvent::TextDelta(
                    String::from_utf8(delta.to_vec()).unwrap(),
                ));
                state.set_answer_width(width);
                state.transcript.append(&mut state.pending_insert);
                state.transcript =
                    consolidate_progressive_answer_parts(std::mem::take(&mut state.transcript));
            }
            state.apply_event(AgentEvent::TextBlockComplete(source.clone()));
            let actual = state
                .transcript
                .iter()
                .chain(&state.pending_insert)
                .flat_map(|line| line_to_text(line, width - 1).lines)
                .collect::<Vec<_>>();
            let expected = line_to_text(
                &Line_::Assistant {
                    text: source.clone(),
                    dim_prefix: false,
                },
                width - 1,
            )
            .lines;
            assert_eq!(actual, expected, "streaming mismatch at {width}");
            let rendered = actual
                .iter()
                .map(rendered_line_text)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(!rendered.contains("Mermaid source"), "{rendered}");
            assert_eq!(rendered.matches(['▶', '◀', '▲', '▼']).count(), 26);
            assert!(actual.iter().all(|line| line.width() < width as usize));
            state.commit_answer_preview();
            state.transcript.append(&mut state.pending_insert);
            state.canonicalize_completed_answers();
            let item = state.transcript.last().unwrap().clone();
            for replay_width in [163, 83, 243] {
                let replay = cached_transcript_render(&mut state, &item, replay_width).0;
                let rows = flatten_lines(&replay).join("\n");
                assert!(!rows.contains("Mermaid source"), "{rows}");
                assert_eq!(rows.matches(['▶', '◀', '▲', '▼']).count(), 26);
            }
            assert!(matches!(&item, Line_::AnswerPart { text, .. } if text == &source));
        }
    }

    #[test]
    fn mermaid_fences_are_themed_and_fall_back_without_discarding_source() {
        let body = "Before\n\n````Mermaid\nflowchart LR\nA[Start] --> B[Done]\n````\n\nAfter";
        let text = markdown_text(body, Style::default(), 100);
        let rendered = flatten_lines(&text).join("\n");
        assert!(rendered.contains("Before") && rendered.contains("After"));
        assert!(rendered.contains('▶'), "{rendered}");
        assert!(!rendered.contains("flowchart"), "{rendered}");
        assert!(
            text.lines
                .iter()
                .flat_map(|line| &line.spans)
                .any(|span| span.style.fg == Some(Color::Cyan))
        );
        let narrow = flatten_lines(&markdown_text(body, Style::default(), 6)).join("\n");
        assert!(narrow.contains("does not fit"), "{narrow}");
        assert!(narrow.contains("A[Start] --> B[Done]"), "{narrow}");
        let unsupported = flatten_lines(&markdown_text(
            "```mermaid\npie\nDogs: 4\n```",
            Style::default(),
            80,
        ))
        .join("\n");
        assert!(unsupported.contains("unsupported syntax"));
        assert!(unsupported.contains("Dogs: 4"));
        let incomplete = flatten_lines(&markdown_text(
            "```mermaid\nflowchart LR\nA --> B",
            Style::default(),
            80,
        ))
        .join("\n");
        assert!(incomplete.contains("flowchart LR"), "{incomplete}");
    }

    #[test]
    fn mermaid_zoom_replay_reflows_and_restores_horizontal_source() {
        let mut state = answer_test_state();
        let source = "```mermaid\nflowchart LR\nV[\"view line 0+64\"] -->|\"zoom(0,64)\"| A[\"0+32, 32+32\"]\nA -->|\"zoom(32,32)\"| B[\"32+16, 48+16\"]\nB -->|\"3 more zooms\"| C[\"40+2, 42+2\"]\nC -->|\"zoom(40,2)\"| D[\"40+1, 41+1\"]\nD -->|\"zoom(41,1)\"| E[\"msg 41, whole\"]\n```";
        state.apply_event(AgentEvent::TextBlockComplete(source.into()));
        state.commit_answer_preview();
        state.set_answer_width(240);
        state.transcript.append(&mut state.pending_insert);
        state.canonicalize_completed_answers();
        let item = state.transcript.last().unwrap().clone();
        for width in [240, 80, 240] {
            let text = cached_transcript_render(&mut state, &item, width).0;
            let rendered = flatten_lines(&text).join("\n");
            assert!(rendered.contains("view line 0+64") && rendered.contains("msg 41, whole"));
            assert!(!rendered.contains("Mermaid source"), "{rendered}");
            assert_eq!(
                rendered
                    .matches(if width == 80 { '▼' } else { '▶' })
                    .count(),
                5,
                "{rendered}"
            );
            assert_eq!(rendered.contains("vertical reflow"), width == 80);
        }
        assert!(matches!(&item, Line_::AnswerPart { text, .. } if text == source));
    }

    #[test]
    fn mermaid_replay_changes_representation_without_changing_transcript_source() {
        let mut state = answer_test_state();
        let source = "```mermaid\nflowchart LR\nA[Start journey] --> B[Done]\n```";
        let item = Line_::Assistant {
            text: source.into(),
            dim_prefix: false,
        };
        let wide = cached_transcript_render(&mut state, &item, 100).0;
        let narrow = cached_transcript_render(&mut state, &item, 12).0;
        assert!(flatten_lines(&wide).join("\n").contains('▶'));
        let fallback = flatten_lines(&narrow).join("\n");
        assert!(fallback.contains("source"), "{fallback}");
        assert!(!fallback.contains(['▶', '▼']), "{fallback}");
        assert!(matches!(&item, Line_::Assistant { text, .. } if text == source));
    }

    fn thinking_units(state: &TuiState) -> Vec<&ThinkingDisplayUnit> {
        state
            .active_thinking
            .as_ref()
            .map(|active| active.units.iter().collect())
            .unwrap_or_default()
    }

    #[test]
    fn thinking_decoder_waits_for_terminated_lines_and_normalizes_split_crlf() {
        let mut decoder = ThinkingLineDecoder::default();
        decoder.push("alpha\r", |_| panic!("unterminated CR"));
        let mut first = Vec::new();
        decoder.push("\nbeta\n ", |line| first.push(line));
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].display_text(), "alpha");
        assert_eq!(first[1].display_text(), "beta");
        assert_eq!(decoder.open_display_text().as_deref(), Some(" "));
    }

    fn thinking_line_belongs_to(line: &Line_, block_id: u64) -> bool {
        TuiState::thinking_block_id(line) == Some(block_id)
    }

    #[test]
    fn thinking_stream_seals_newlines_and_keeps_open_tail_live() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        state.apply_event(AgentEvent::ThinkingDelta(
            "first line\nsecond line\n\nthird".to_string(),
        ));

        let units = thinking_units(&state);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].text, "first line");
        assert!(units[0].section_start);
        assert_eq!(units[1].text, "second line");
        assert!(!units[1].section_start);
        let open = state
            .active_thinking
            .as_ref()
            .expect("active thinking")
            .open_units();
        assert_eq!(
            open,
            vec![ThinkingDisplayUnit {
                text: "third".to_string(),
                section_start: true,
            }]
        );
        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::ThinkingUnit {
                    section_start: true,
                    ..
                },
                Line_::ThinkingUnit {
                    section_start: false,
                    ..
                }
            ]
        ));
    }

    #[test]
    fn sanitized_empty_thinking_line_starts_a_new_section() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ThinkingDelta(
            "first\n\u{0007}\nsecond\n".to_string(),
        ));

        let units = thinking_units(&state);
        assert_eq!(units.len(), 2);
        assert_eq!(units[0].text, "first");
        assert!(units[0].section_start);
        assert_eq!(units[1].text, "second");
        assert!(units[1].section_start);
    }

    #[test]
    fn sanitized_blank_ends_payload_thinking_section() {
        let mut active = ActiveThinking::new(1, ContextMode::Frugal);
        active.push("to=functions.bash\n{\n\u{0007}\nafter\n");
        assert_eq!(active.units.len(), 2);
        assert_eq!(active.units[1].text, "after");
        assert!(active.units[1].section_start);
    }

    #[test]
    fn overlong_blank_thinking_line_has_no_live_omission() {
        let mut active = ActiveThinking::new(1, ContextMode::Standard);
        active.push(&" ".repeat(THINKING_LINE_DISPLAY_BYTES + 1));
        assert!(active.open_units().is_empty());
        active.finish();
        assert!(active.units.is_empty());
    }

    #[test]
    fn thinking_unit_cap_also_bounds_the_open_preview() {
        let mut active = ActiveThinking::new(1, ContextMode::Standard);
        active.push(&"line\n".repeat(THINKING_UNIT_DISPLAY_CAP));
        active.push("not another displayed line");
        let open = active.open_units();
        assert_eq!(open.len(), 1);
        assert_eq!(
            open[0].text,
            "[additional thinking lines omitted from display]"
        );
        active.push("\nmore\n");
        assert_eq!(active.units.len(), THINKING_UNIT_DISPLAY_CAP + 1);
        assert_eq!(active.units.last().unwrap().text, open[0].text);
        assert!(active.open_units().is_empty());
    }

    #[test]
    fn overlong_xml_close_restores_following_thinking_lines() {
        for prefix in ["<tool_call>", "<tool_call>\n"] {
            let raw = format!(
                "{prefix}{}</tool_call>\nafter\n",
                "x".repeat(THINKING_LINE_DISPLAY_BYTES)
            );
            let mut active = ActiveThinking::new(1, ContextMode::Frugal);
            active.push(&raw);
            assert!(active.units.iter().any(|unit| unit.text == "after"));
            assert!(!active.units.iter().any(|unit| unit.text.contains("xxxx")));
        }
    }

    #[test]
    fn overlong_xml_thinking_keeps_payload_hidden_until_a_trusted_close() {
        for suffix in [
            "",
            "</tool_call><tool_call>",
            "\u{001b}]0;</tool_call>\u{0007}",
        ] {
            let mut active = ActiveThinking::new(1, ContextMode::Frugal);
            active.push(&format!(
                "<tool_call>\n<tool_call>{}{suffix}\nprivate payload\n</tool_call>\nafter\n",
                "x".repeat(THINKING_LINE_DISPLAY_BYTES)
            ));
            assert!(active.units.iter().any(|unit| unit.text == "after"));
            assert!(
                !active
                    .units
                    .iter()
                    .any(|unit| unit.text.contains("private"))
            );
        }
    }

    #[test]
    fn thinking_open_xml_units_obey_the_remaining_display_budget() {
        let mut active = ActiveThinking::new(1, ContextMode::Frugal);
        active.push(&"line\n".repeat(THINKING_UNIT_DISPLAY_CAP - 1));
        active.push("before <tool_call>private</tool_call> after");
        let preview = active.open_units();
        assert_eq!(preview.len(), 2);
        assert_eq!(preview[0].text, "before");
        assert_eq!(preview[1].text, THINKING_UNITS_OMITTED);
        active.finish();
        assert_eq!(&active.units[THINKING_UNIT_DISPLAY_CAP - 1..], preview);
    }

    #[test]
    fn thinking_decoder_handles_newline_flood_without_accumulating_lines() {
        let mut decoder = ThinkingLineDecoder::default();
        let mut completed = 0;
        decoder.push(&"\n".repeat(1024 * 1024), |line| {
            assert!(line.is_empty());
            completed += 1;
        });
        assert_eq!(completed, 1024 * 1024);
        assert!(decoder.open_display_text().is_none());
    }

    #[test]
    fn thinking_display_is_independent_of_delta_boundaries() {
        for mode in [ContextMode::Standard, ContextMode::Frugal] {
            let raw = "α\r\nβ\rγ\u{2028}\n\u{0007}\nstart <tool_call>\nprivate\n</tool_call> after <tool_call>hidden</tool_call> end\nopen";
            let mut expected = ActiveThinking::new(1, mode);
            expected.push(raw);
            expected.finish();
            for split in raw.char_indices().map(|(index, _)| index) {
                let mut actual = ActiveThinking::new(1, mode);
                actual.push(&raw[..split]);
                actual.push(&raw[split..]);
                actual.finish();
                assert_eq!(actual.units, expected.units, "split {split}");
            }
        }
    }

    #[test]
    fn thinking_completion_appends_withheld_tail_without_duplication() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ThinkingDelta("first\nsec".to_string()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "first\nsecond".to_string(),
        ));

        let displayed = state
            .pending_insert
            .iter()
            .filter_map(|line| match line {
                Line_::ThinkingUnit { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(displayed, vec!["first", "second"]);
        assert_eq!(state.thinking_reconcile_mismatches, 0);
        assert!(state.active_thinking.is_none());
        assert_eq!(state.provisional_thinking.len(), 1);

        state.apply_event(AgentEvent::ThinkingPreviewCommitted);
        assert!(state.provisional_thinking.is_empty());
        state.apply_event(AgentEvent::ThinkingPreviewDiscarded);
        assert!(
            state
                .pending_insert
                .iter()
                .any(|line| matches!(line, Line_::ThinkingUnit { text, .. } if text == "first"))
        );
    }

    #[test]
    fn thinking_mismatch_replaces_provisional_units_with_authoritative_text() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.api_family = "chatgpt-responses".to_string();
        state.apply_event(AgentEvent::ThinkingDelta("wrong\n".to_string()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "authoritative\nanswer".to_string(),
        ));

        let displayed = state
            .pending_insert
            .iter()
            .filter_map(|line| match line {
                Line_::ThinkingUnit { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(displayed, vec!["authoritative", "answer"]);
        assert_eq!(state.thinking_reconcile_mismatches, 1);
        assert!(state.debug_events.iter().any(|event| {
            event.contains("thinking reconcile mismatch") && event.contains("chatgpt-responses")
        }));
    }

    #[test]
    fn empty_thinking_completion_rolls_back_pending_retry_and_transcript() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ThinkingDelta("one\ntwo\nthree".to_string()));
        let block_id = state.active_thinking.as_ref().unwrap().block_id;
        let pending = state.pending_insert.pop().expect("second pending unit");
        let committed = state.pending_insert.pop().expect("first pending unit");
        state.prepared_insert_retry.push(pending);
        state.transcript.push(committed);

        state.apply_event(AgentEvent::ThinkingBlockComplete(String::new()));

        assert!(
            !state
                .pending_insert
                .iter()
                .any(|line| thinking_line_belongs_to(line, block_id))
        );
        assert!(
            !state
                .prepared_insert_retry
                .iter()
                .any(|line| thinking_line_belongs_to(line, block_id))
        );
        assert!(
            !state
                .transcript
                .iter()
                .any(|line| thinking_line_belongs_to(line, block_id))
        );
        assert!(state.transcript_needs_rebuild);
        assert!(state.visual_transaction_pending);
        assert!(state.active_thinking.is_none());
        assert!(state.provisional_thinking.is_empty());
    }

    #[test]
    fn thinking_preview_discard_rolls_back_only_thinking() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.history_chars = 100;
        state.apply_event(AgentEvent::TextDelta("draft".to_string()));
        state.apply_event(AgentEvent::ThinkingDelta("analysis\nopen".to_string()));
        assert!(state.active_thinking.is_some());

        state.apply_event(AgentEvent::ThinkingPreviewDiscarded);

        assert_eq!(state.streaming_text, "draft");
        assert!(state.streaming_thinking.is_empty());
        assert!(state.active_thinking.is_none());
        assert!(state.provisional_thinking.is_empty());
        assert_eq!(state.stream_chars, 5);
        assert_eq!(state.history_chars, 105);
        assert!(
            !state
                .pending_insert
                .iter()
                .any(|line| matches!(line, Line_::ThinkingUnit { .. } | Line_::ThinkingGap { .. }))
        );
    }

    #[test]
    fn failed_turn_end_commits_sealed_thinking_instead_of_rolling_back() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ThinkingDelta("completed block".to_string()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "completed block".to_string(),
        ));
        state.apply_event(AgentEvent::ThinkingDelta(
            "sealed line\nopen tail".to_string(),
        ));
        state.transcript_needs_rebuild = false;
        let sealed_units = |state: &TuiState| {
            state
                .pending_insert
                .iter()
                .filter_map(|line| match line {
                    Line_::ThinkingUnit { text, .. } => Some(text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(sealed_units(&state), ["completed block", "sealed line"]);

        state.apply_event(AgentEvent::TurnEnd {
            usage: Usage::default(),
            failed: true,
        });

        assert!(state.provisional_thinking.is_empty());
        assert!(state.active_thinking.is_none());
        assert!(state.streaming_thinking.is_empty());
        assert!(!state.transcript_needs_rebuild);
        assert_eq!(sealed_units(&state), ["completed block", "sealed line"]);

        state.apply_event(AgentEvent::TurnStart);
        state.apply_event(AgentEvent::ThinkingPreviewDiscarded);
        assert!(!state.transcript_needs_rebuild);
        assert_eq!(sealed_units(&state), ["completed block", "sealed line"]);
    }

    #[test]
    fn stream_retry_discard_removes_completed_and_open_thinking_blocks() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ThinkingDelta("completed block".to_string()));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "completed block".to_string(),
        ));
        state.apply_event(AgentEvent::ThinkingDelta("open block\ntail".to_string()));
        assert_eq!(state.provisional_thinking.len(), 1);
        assert!(state.active_thinking.is_some());

        state.apply_event(AgentEvent::ThinkingPreviewDiscarded);

        assert!(state.provisional_thinking.is_empty());
        assert!(state.active_thinking.is_none());
        assert!(
            !state
                .pending_insert
                .iter()
                .any(|line| matches!(line, Line_::ThinkingUnit { .. } | Line_::ThinkingGap { .. }))
        );
    }

    #[test]
    fn thinking_rollback_rebuilds_backend_history_without_stale_units() {
        use ratatui::backend::TestBackend;
        use ratatui::{TerminalOptions, Viewport};

        let mut terminal = Terminal::with_options(
            ReplayBackend::new(TestBackend::new(80, 12)),
            TerminalOptions {
                viewport: Viewport::Inline(4),
            },
        )
        .unwrap();
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.queue(Line_::Assistant {
            text: "surviving-before".to_string(),
            dim_prefix: false,
        });
        state.apply_thinking_delta("discarded-thinking\n".repeat(30));
        let width = current_transcript_pane_width(&mut terminal, &state).unwrap();
        flush_pending_insert(&mut terminal, &mut state, width).unwrap();
        assert!(terminal.backend().inner.scrollback().area.height > 0);
        state.apply_event(AgentEvent::ThinkingPreviewDiscarded);
        assert!(transcript_requires_rebuild(&state, width));
        state.queue(Line_::Assistant {
            text: "surviving-after".to_string(),
            dim_prefix: false,
        });
        rebuild_transcript_from_origin(&mut terminal, &mut state, width).unwrap();
        flush_pending_insert(&mut terminal, &mut state, width).unwrap();
        let rendered = terminal
            .backend()
            .inner
            .scrollback()
            .content
            .iter()
            .chain(terminal.backend().inner.buffer().content.iter())
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(!rendered.contains("discarded-thinking"), "{rendered}");
        assert_eq!(rendered.matches("surviving-before").count(), 1);
        assert_eq!(rendered.matches("surviving-after").count(), 1);
    }

    #[test]
    fn rollback_repairs_spacing_between_surviving_history_blocks() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.queue(Line_::Assistant {
            text: "before".to_string(),
            dim_prefix: false,
        });
        state.apply_event(AgentEvent::ThinkingDelta("analysis".to_string()));
        state.apply_event(AgentEvent::ThinkingBlockComplete("analysis".to_string()));
        state.queue(Line_::Tool {
            call_tag: "#1.1".to_string(),
            name: "rg".to_string(),
            summary: "rg: check".to_string(),
            ok: Some(true),
            content: "match".to_string(),
            group_count: 1,
            group_lines: 1,
            group_chunks: Vec::new(),
            duration_secs: 0,
            denied: false,
            dim: false,
            density_rank: 1,
            expanded: false,
        });

        state.apply_event(AgentEvent::ThinkingPreviewDiscarded);

        assert!(matches!(
            state.pending_insert.as_slice(),
            [Line_::Assistant { .. }, Line_::Blank, Line_::Tool { .. }]
        ));
    }

    #[test]
    fn frugal_thinking_redaction_stays_stateful_across_sealed_lines() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.context_mode = ContextMode::Frugal;
        for delta in [
            "to=functions.bash\n",
            "{\n",
            "  \"command\": \"cargo test\"\n",
            "}\n\n",
            "safe tail",
        ] {
            state.apply_event(AgentEvent::ThinkingDelta(delta.to_string()));
        }

        let active = state.active_thinking.as_ref().expect("active thinking");
        let sealed = active
            .units
            .iter()
            .map(|unit| unit.text.as_str())
            .collect::<Vec<_>>();
        assert_eq!(sealed, vec![pseudo_tool_redaction_marker()]);
        assert!(!sealed.iter().any(|line| line.contains("cargo test")));
        assert_eq!(active.open_units()[0].text, "safe tail");
    }

    #[test]
    fn frugal_thinking_redaction_preserves_same_line_xml_surrounding_text() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.context_mode = ContextMode::Frugal;
        state.apply_event(AgentEvent::ThinkingDelta(
            "before <tool_call>secret payload</tool_call> after\n".to_string(),
        ));

        let sealed = thinking_units(&state)
            .into_iter()
            .map(|unit| unit.text.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            sealed,
            vec!["before", pseudo_tool_redaction_marker(), "after"]
        );
        assert!(!sealed.iter().any(|line| line.contains("secret payload")));

        state.apply_event(AgentEvent::ThinkingDelta(
            "<tool_call>second secret</tool_call>\n".to_string(),
        ));
        let sealed = thinking_units(&state)
            .into_iter()
            .map(|unit| unit.text.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            sealed,
            vec![
                "before",
                pseudo_tool_redaction_marker(),
                "after",
                pseudo_tool_redaction_marker()
            ]
        );
        assert!(!sealed.iter().any(|line| line.contains("second secret")));
    }

    #[test]
    fn multiline_xml_close_does_not_create_a_false_thinking_section() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.context_mode = ContextMode::Frugal;
        state.apply_event(AgentEvent::ThinkingDelta(
            "before <tool_call>\nsecret\n</tool_call>\nafter\n".to_string(),
        ));

        let units = thinking_units(&state);
        assert_eq!(units.len(), 3);
        assert_eq!(units[0].text, "before");
        assert!(units[0].section_start);
        assert_eq!(units[1].text, pseudo_tool_redaction_marker());
        assert!(!units[1].section_start);
        assert_eq!(units[2].text, "after");
        assert!(!units[2].section_start);
    }

    #[test]
    fn overlong_xml_payload_does_not_hide_text_after_the_close() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.context_mode = ContextMode::Frugal;
        state.apply_event(AgentEvent::ThinkingDelta(format!(
            "before <tool_call>\n{}\n</tool_call> after\n",
            "x".repeat(THINKING_LINE_DISPLAY_BYTES * 2)
        )));

        let sealed = thinking_units(&state)
            .into_iter()
            .map(|unit| unit.text.as_str())
            .collect::<Vec<_>>();
        assert_eq!(
            sealed,
            vec!["before", pseudo_tool_redaction_marker(), "after"]
        );
        assert!(!sealed.iter().any(|line| line.contains('x')));
    }

    #[test]
    fn live_and_committed_thinking_use_identical_rows_and_styles() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ThinkingDelta(
            "one long line that wraps identically".to_string(),
        ));
        let active = state.active_thinking.as_ref().expect("active thinking");
        let open = active.open_units().pop().expect("open unit");
        let live = Text::from(render_thinking_unit(&open.text, open.section_start, 18));
        let committed = line_to_text(
            &Line_::ThinkingUnit {
                block_id: active.block_id,
                text: open.text,
                section_start: open.section_start,
            },
            18,
        );
        assert_eq!(live, committed);
    }

    #[test]
    fn long_thinking_line_uses_bounded_display_representation() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let raw = "x".repeat(THINKING_LINE_DISPLAY_BYTES * 2);
        state.apply_event(AgentEvent::ThinkingDelta(raw.clone()));
        let open = state
            .active_thinking
            .as_ref()
            .expect("active thinking")
            .open_units();
        assert_eq!(open.len(), 1);
        assert!(open[0].text.contains("long thinking line omitted"));
        assert!(open[0].text.len() < 128);
        assert_eq!(state.streaming_thinking.len(), raw.len());
    }

    #[test]
    fn verbose_toggle_rolls_back_and_replays_active_thinking() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ThinkingDelta("first\nsecond".to_string()));
        assert!(
            state
                .pending_insert
                .iter()
                .any(|line| matches!(line, Line_::ThinkingUnit { .. }))
        );

        state.verbose = false;
        state.sync_active_thinking_visibility();
        assert!(
            !state
                .pending_insert
                .iter()
                .any(|line| matches!(line, Line_::ThinkingUnit { .. }))
        );

        state.verbose = true;
        state.sync_active_thinking_visibility();
        assert!(
            state
                .pending_insert
                .iter()
                .any(|line| matches!(line, Line_::ThinkingUnit { text, .. } if text == "first"))
        );
        assert_eq!(state.streaming_thinking, "first\nsecond");
    }

    #[test]
    fn home_tilde_requires_a_path_component_boundary() {
        assert_eq!(
            home_tilde_with_home("/home/alice/project", "/home/alice"),
            "~/project"
        );
        assert_eq!(
            home_tilde_with_home("/home/alice2/project", "/home/alice"),
            "/home/alice2/project"
        );
        assert_eq!(
            home_tilde_with_home(r"C:\Users\Alice\repo", r"C:\Users\Alice\"),
            "~/repo"
        );
    }

    #[test]
    fn welcome_banner_orients_with_facts_tip_and_cached_git() {
        let banner = welcome_banner(
            "~/Documents/Projects/Screener",
            "gpt-5.5",
            ThinkingEffort::Medium,
            ApprovalProfile::Always,
            5,
            Some("main (dirty)"),
            0,
        );
        let text = line_to_text(&Line_::Banner(banner), 120);
        let lines = flatten_lines(&text);

        assert_eq!(lines.len(), 7);
        assert!(lines[0].starts_with(" ◆ Dext  v"), "{}", lines[0]);
        assert!(
            lines[0].ends_with("~/Documents/Projects/Screener · main ✗"),
            "{}",
            lines[0]
        );
        assert_eq!(lines[1], format!(" {}", "─".repeat(118)));
        assert_eq!(lines[2], "  Model       GPT-5.5 · Medium reasoning");
        assert_eq!(
            lines[3],
            "  Approval    Trust mode · 5 privileged tools run without confirmation"
        );
        assert_eq!(lines[4], lines[1]);
        assert_eq!(
            lines[5],
            "  Tip         Type / to browse commands and their arguments."
        );
        assert_eq!(lines[6], "");
        assert!(!lines.iter().any(|line| {
            line.contains("Sandbox") || line.contains("Context") || line.contains("keys")
        }));
        assert_eq!(
            span_style_for(&text, "Trust mode")
                .expect("approval style")
                .fg,
            Some(Color::Yellow)
        );
        assert_eq!(
            span_style_for(&text, "◆ Dext").expect("brand style").fg,
            Some(Color::Cyan)
        );
    }

    #[test]
    fn welcome_tips_rotate_by_session_index() {
        let first = welcome_banner(
            ".",
            "gpt-5.5",
            ThinkingEffort::Medium,
            ApprovalProfile::Ask,
            0,
            None,
            0,
        );
        let second = welcome_banner(
            ".",
            "gpt-5.5",
            ThinkingEffort::Medium,
            ApprovalProfile::Ask,
            0,
            None,
            1,
        );
        let wrapped = welcome_banner(
            ".",
            "gpt-5.5",
            ThinkingEffort::Medium,
            ApprovalProfile::Ask,
            0,
            None,
            TIPS.len(),
        );

        assert_ne!(first.tip_index, second.tip_index);
        assert_eq!(first.tip_index, wrapped.tip_index);
        assert!((5..=8).contains(&TIPS.len()));
    }

    #[test]
    fn welcome_right_alignment_padding_uses_terminal_cells() {
        let left = " ◆ Dext  v0.1.0";
        let right = "~/界/Dext · main ✓";
        let padding = welcome_right_alignment_padding(left, right, 80, 3).expect("fits");

        assert_eq!(
            welcome_width(left) + padding + welcome_width(right),
            80,
            "right edge must land on the requested terminal cell"
        );
        assert!(welcome_right_alignment_padding(left, right, 20, 3).is_none());
    }

    #[test]
    fn welcome_path_truncation_preserves_the_useful_tail_and_cell_budget() {
        let path = "~/Documents/界面/Projects/VeryLongRepositoryName";
        let truncated = truncate_path_for_cells(path, 24);

        assert!(truncated.starts_with("..."), "{truncated}");
        assert!(truncated.ends_with("RepositoryName"), "{truncated}");
        assert!(welcome_width(&truncated) <= 24, "{truncated}");
    }

    #[test]
    fn welcome_narrow_width_drops_the_right_brand_segment() {
        let banner = welcome_banner(
            "~/Documents/Projects/Screener",
            "gpt-5.5",
            ThinkingEffort::Medium,
            ApprovalProfile::Ask,
            0,
            Some("main"),
            0,
        );
        let narrow = flatten_lines(&line_to_text(&Line_::Banner(banner.clone()), 79));
        let eighty = flatten_lines(&line_to_text(&Line_::Banner(banner), 80));

        assert_eq!(
            narrow[0],
            format!(" ◆ Dext  v{}", env!("CARGO_PKG_VERSION"))
        );
        assert!(!narrow[0].contains("Screener"), "{}", narrow[0]);
        assert!(eighty[0].contains("Screener · main ✓"), "{}", eighty[0]);
    }

    #[test]
    fn welcome_stays_single_line_aligned_at_target_widths() {
        let banner = welcome_banner(
            "~/Documents/Projects/ARepositoryWithALongName",
            "gpt-5.6-terra",
            ThinkingEffort::Medium,
            ApprovalProfile::Always,
            7,
            Some("feature/welcome-screen (dirty)"),
            3,
        );

        for width in [60u16, 80, 120] {
            let text = line_to_text(&Line_::Banner(banner.clone()), width);
            let lines = flatten_lines(&text);
            assert_eq!(lines.len(), 7, "width {width}: {lines:?}");
            assert!(
                lines
                    .iter()
                    .all(|line| welcome_width(line) <= width as usize),
                "width {width}: {lines:?}"
            );
            assert_eq!(welcome_width(&lines[1]), width.saturating_sub(1) as usize);
            assert_eq!(welcome_width(&lines[4]), width.saturating_sub(1) as usize);
        }
    }

    #[test]
    fn welcome_brand_and_facts_do_not_wrap_at_tiny_widths() {
        let banner = welcome_banner(
            "/tmp/repository",
            "gpt-5.6-terra",
            ThinkingEffort::Medium,
            ApprovalProfile::Always,
            7,
            Some("main (dirty)"),
            0,
        );

        for width in 1u16..20 {
            let lines = flatten_lines(&line_to_text(&Line_::Banner(banner.clone()), width));
            assert_eq!(lines.len(), 7, "width {width}: {lines:?}");
            assert!(
                lines
                    .iter()
                    .all(|line| welcome_width(line) <= width as usize),
                "width {width}: {lines:?}"
            );
        }
    }

    #[test]
    fn welcome_metadata_is_forced_to_single_lines() {
        let banner = welcome_banner(
            "/tmp/repo\nspoofed\tpath",
            "model\nspoofed",
            ThinkingEffort::Medium,
            ApprovalProfile::Ask,
            0,
            Some("main\nspoofed (dirty)"),
            0,
        );
        let lines = flatten_lines(&line_to_text(&Line_::Banner(banner), 120));

        assert_eq!(lines.len(), 7, "{lines:?}");
        assert!(lines[0].contains("spoofed path · main spoofed ✗"));
        assert!(!lines.iter().any(|line| line.contains(['\n', '\r', '\t'])));
        assert_eq!(lines[2], "  Model       model spoofed · Medium reasoning");
    }

    fn flatten_lines(text: &Text<'_>) -> Vec<String> {
        text.lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect()
    }

    fn draw_to_lines(width: u16, height: u16, state: &mut TuiState) -> Vec<String> {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal.draw(|frame| draw(frame, state)).expect("draw");
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn help_overlay_scrolls_to_last_entry_at_narrow_and_normal_widths() {
        for width in [38, 80] {
            let mut state = TuiState::new(
                "test-model".to_string(),
                8192,
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            state.show_help = true;
            let first = draw_to_lines(width, VIEWPORT_HEIGHT, &mut state).join("\n");
            assert!(
                first.contains("keymap") && first.contains("Enter"),
                "{first}"
            );
            state.help_scroll = usize::MAX;
            let last = draw_to_lines(width, VIEWPORT_HEIGHT, &mut state).join("\n");
            assert!(
                last.contains("?/Esc close") && last.contains("Branch(master"),
                "{last}"
            );
            assert!(state.help_scroll > 0);
            let full = help_overlay_text(width - 2);
            let (_, visible, total) =
                help_overlay_layout(Rect::new(0, 0, width, VIEWPORT_HEIGHT), &full);
            assert_eq!(state.help_scroll, total - visible);
            let smaller = draw_to_lines(28, VIEWPORT_HEIGHT, &mut state).join("\n");
            assert!(
                smaller.contains("help") && state.help_scroll > 0,
                "{smaller}"
            );
            state.help_scroll = usize::MAX;
            let last_narrow = draw_to_lines(28, VIEWPORT_HEIGHT, &mut state).join("\n");
            assert!(last_narrow.contains("?/Esc close"), "{last_narrow}");
        }
    }

    #[test]
    fn help_navigation_and_cancel_keep_composer_intact() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            8192,
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "draft".to_string();
        state.cursor = 5;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (runtime, _) = tokio::sync::mpsc::unbounded_channel();
        let (steering, _) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::F(1), KeyModifiers::empty()),
            &tx,
            &runtime,
            &steering,
            &interrupt,
        );
        assert!(state.show_help);
        for code in [KeyCode::PageDown, KeyCode::Char('x'), KeyCode::Enter] {
            handle_key(
                &mut state,
                KeyEvent::new(code, KeyModifiers::empty()),
                &tx,
                &runtime,
                &steering,
                &interrupt,
            );
        }
        assert_eq!(state.help_scroll, 6);
        assert_eq!(state.input, "draft");
        assert!(rx.try_recv().is_err());
        handle_paste(&mut state, "ignored".to_string());
        assert_eq!(state.input, "draft");
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()),
            &tx,
            &runtime,
            &steering,
            &interrupt,
        );
        assert!(!state.show_help);
        assert_eq!(state.input, "draft");
    }

    #[test]
    fn resume_picker_selects_by_path_and_rejects_stale_results() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            8192,
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "/resume".to_string();
        state.cursor = state.input.len();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (runtime, _) = tokio::sync::mpsc::unbounded_channel();
        let (steering, _) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));
        let key = |state: &mut TuiState, code| {
            handle_key(
                state,
                KeyEvent::new(code, KeyModifiers::empty()),
                &tx,
                &runtime,
                &steering,
                &interrupt,
            )
        };
        key(&mut state, KeyCode::Enter);
        let (request_id, cancelled) = match rx.try_recv().expect("picker request") {
            FromTui::ResumeChoices(id, cancelled) => (id, cancelled),
            _ => panic!("unexpected command"),
        };
        key(&mut state, KeyCode::Esc);
        assert!(cancelled.load(Ordering::Relaxed));
        assert_eq!(state.input, "/resume");
        apply_tui_message(
            &mut state,
            ToTui::ResumeChoices {
                request_id,
                result: Ok(ResumePage {
                    choices: vec![ResumeChoice {
                        label: "stale".to_string(),
                        started: "2023-11-14 22:13:20 UTC".to_string(),
                        path: PathBuf::from("stale.jsonl"),
                    }],
                    remaining: None,
                }),
            },
        );
        assert!(state.resume_picker.is_none());
        key(&mut state, KeyCode::Enter);
        let fresh_id = match rx.try_recv().expect("new picker request") {
            FromTui::ResumeChoices(id, _) => id,
            _ => panic!("unexpected command"),
        };
        assert_ne!(request_id, fresh_id);
        apply_tui_message(
            &mut state,
            ToTui::ResumeChoices {
                request_id: fresh_id,
                result: Ok(ResumePage {
                    choices: vec![
                        ResumeChoice {
                            label: "Latest".to_string(),
                            started: "2023-11-14 22:13:20 UTC".to_string(),
                            path: PathBuf::from("latest.jsonl"),
                        },
                        ResumeChoice {
                            label: "Named · saved".to_string(),
                            started: "2023-11-14 22:13:20 UTC".to_string(),
                            path: PathBuf::from("saved.jsonl"),
                        },
                    ],
                    remaining: None,
                }),
            },
        );
        key(&mut state, KeyCode::Down);
        let rendered = draw_to_lines(76, VIEWPORT_HEIGHT, &mut state).join("\n");
        assert!(
            rendered.contains("Named · saved")
                && rendered.contains("2023-11-14 22:13:20 UTC")
                && rendered.contains("2/2"),
            "{rendered}"
        );
        key(&mut state, KeyCode::Enter);
        assert!(
            matches!(rx.try_recv(), Ok(FromTui::ResumeSelected(path)) if path == Path::new("saved.jsonl"))
        );
        assert!(state.resume_picker.is_none() && state.input.is_empty());
    }

    #[test]
    fn resume_picker_load_failure_returns_to_ready_and_surfaces_error() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            8192,
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.status = "resuming session".to_string();
        state.resume_loading = true;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (runtime, _) = tokio::sync::mpsc::unbounded_channel();
        let (steering, _) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
            &tx,
            &runtime,
            &steering,
            &interrupt,
        );
        handle_paste(&mut state, "unexpected prompt".to_string());
        assert!(rx.try_recv().is_err());
        assert!(state.input.is_empty());
        apply_tui_message(
            &mut state,
            ToTui::ResumeLoadFailed("bad message on line 2".to_string()),
        );
        assert!(!state.resume_loading);
        assert_eq!(state.status, "ready");
        assert!(
            matches!(state.pending_insert.last(), Some(Line_::Error(error)) if error.contains("bad message on line 2"))
        );
    }

    #[test]
    fn resume_picker_cancel_keeps_draft_and_permission_preempts_it() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            8192,
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "/resume".to_string();
        state.cursor = state.input.len();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (runtime, _) = tokio::sync::mpsc::unbounded_channel();
        let (steering, _) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));
        let key = |state: &mut TuiState, code| {
            handle_key(
                state,
                KeyEvent::new(code, KeyModifiers::empty()),
                &tx,
                &runtime,
                &steering,
                &interrupt,
            )
        };
        key(&mut state, KeyCode::Enter);
        let request_id = match rx.try_recv().expect("picker request") {
            FromTui::ResumeChoices(id, _) => id,
            _ => panic!("unexpected command"),
        };
        apply_tui_message(
            &mut state,
            ToTui::ResumeChoices {
                request_id,
                result: Ok(ResumePage {
                    choices: vec![ResumeChoice {
                        label: "Named · saved".to_string(),
                        started: "2023-11-14 22:13:20 UTC".to_string(),
                        path: PathBuf::from("saved.jsonl"),
                    }],
                    remaining: None,
                }),
            },
        );
        key(&mut state, KeyCode::Esc);
        assert_eq!(state.input, "/resume");
        assert!(state.resume_picker.is_none() && rx.try_recv().is_err());
        key(&mut state, KeyCode::Enter);
        assert!(matches!(rx.try_recv(), Ok(FromTui::ResumeChoices(..))));
        let (reply, _) = std::sync::mpsc::sync_channel(0);
        apply_tui_message(
            &mut state,
            ToTui::PermissionRequest {
                name: "bash".to_string(),
                input: serde_json::json!({"command":"pwd"}),
                responder: reply,
            },
        );
        assert!(state.pending_perm.is_some() && state.resume_request.is_none());
        assert_eq!(state.input, "/resume");
    }

    #[test]
    fn resume_picker_login_mode_cancels_pending_discovery() {
        let mut state = TuiState::new(
            "m".into(),
            8192,
            ".".into(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (request_id, cancelled) = state.start_resume_request();
        state.apply_event(AgentEvent::LoginInputMode {
            provider: Some("openai".into()),
        });
        assert!(cancelled.load(Ordering::Relaxed));
        apply_tui_message(
            &mut state,
            ToTui::ResumeChoices {
                request_id,
                result: Err("stale result".into()),
            },
        );
        assert!(state.resume_request.is_none() && state.resume_picker.is_none());
        assert!(state.status.contains("waiting for openai credentials"));
    }

    #[test]
    fn resume_picker_can_page_past_invalid_headers() {
        let mut state = TuiState::new(
            "test-model".into(),
            8192,
            ".".into(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let candidates = (0..RESUME_PAGE_CANDIDATES * 2)
            .map(|_| (String::new(), PathBuf::new()))
            .collect::<Vec<_>>();
        let first = ResumeDiscovery {
            candidates: candidates.into_iter(),
            seat: None,
            project_key: None,
        }
        .next_page(&AtomicBool::new(false));
        assert!(first.choices.is_empty());
        state.resume_request = Some(ResumeRequest::default());
        apply_tui_message(
            &mut state,
            ToTui::ResumeChoices {
                request_id: 0,
                result: Ok(first),
            },
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        assert!(handle_resume_picker_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
            &tx,
        ));
        let FromTui::ResumeMore(request_id, remaining, cancelled) = rx.try_recv().unwrap() else {
            panic!("expected another page");
        };
        let last = remaining.next_page(&cancelled);
        assert!(last.choices.is_empty() && last.remaining.is_none());
        apply_tui_message(
            &mut state,
            ToTui::ResumeChoices {
                request_id,
                result: Ok(last),
            },
        );
        assert!(state.resume_picker.is_none() && state.resume_request.is_none());
        assert_eq!(state.status, "ready");
    }

    #[test]
    fn resume_picker_discovers_latest_autosaved_and_named_sessions() {
        let _guard = env_lock();
        let root = std::env::temp_dir().join(format!(
            "dext-tui-resume-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock drift")
                .as_nanos(),
        ));
        let sessions = root.join("sessions");
        std::fs::create_dir_all(sessions.join("autosaved-1")).expect("create sessions");
        std::fs::create_dir_all(sessions.join("autosaved-2")).expect("create second session");
        let source = include_str!("../tests/fixtures/state/sessions/v1.jsonl");
        let foreign_root = root.join("foreign-project");
        std::fs::create_dir_all(&foreign_root).expect("create foreign project");
        let seated = |id: &str, sandbox: &Path| {
            serde_json::json!({
                "version": 3, "model": "fixture", "system": "fixture-system",
                "seat": { "id": id }, "sandbox": sandbox,
            })
            .to_string()
        };
        std::fs::write(sessions.join("seat-good.jsonl"), seated("planner", &root))
            .expect("write matching seat");
        std::fs::write(
            sessions.join("seat-other.jsonl"),
            seated("different-seat", &root),
        )
        .expect("write different seat");
        std::fs::write(
            sessions.join("seat-foreign.jsonl"),
            seated("planner", &foreign_root),
        )
        .expect("write foreign project");
        std::fs::write(sessions.join("_latest.jsonl"), source).expect("write latest");
        std::fs::write(sessions.join("autosaved-1/_latest.jsonl"), source)
            .expect("write autosaved");
        std::fs::write(sessions.join("autosaved-2/_latest.jsonl"), source)
            .expect("write second autosaved");
        std::fs::write(sessions.join("saved.jsonl"), source).expect("write named");
        std::fs::write(sessions.join("broken.jsonl"), "invalid session").expect("write invalid");
        let tied = std::time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for relative in [
            "_latest.jsonl",
            "autosaved-1/_latest.jsonl",
            "autosaved-2/_latest.jsonl",
        ] {
            std::fs::OpenOptions::new()
                .write(true)
                .open(sessions.join(relative))
                .unwrap()
                .set_times(std::fs::FileTimes::new().set_modified(tied))
                .unwrap();
        }
        std::fs::create_dir_all(sessions.join("not-a-file/_latest.jsonl")).unwrap();
        let previous = std::env::var_os("DEXT_SESSIONS_DIR");
        unsafe {
            std::env::set_var("DEXT_SESSIONS_DIR", &sessions);
        }
        let latest = crate::session::latest_session_path(&root);
        let choices = ResumeDiscovery::start(&root, None, &AtomicBool::new(false))
            .unwrap()
            .next_page(&AtomicBool::new(false))
            .choices;
        let seat_choices =
            ResumeDiscovery::start(&root, Some("missing-seat".into()), &AtomicBool::new(false))
                .unwrap()
                .next_page(&AtomicBool::new(false))
                .choices;
        let planner_choices =
            ResumeDiscovery::start(&root, Some("planner".into()), &AtomicBool::new(false))
                .unwrap()
                .next_page(&AtomicBool::new(false))
                .choices;
        unsafe {
            if let Some(previous) = previous {
                std::env::set_var("DEXT_SESSIONS_DIR", previous);
            } else {
                std::env::remove_var("DEXT_SESSIONS_DIR");
            }
        }
        std::fs::remove_dir_all(&root).expect("remove fixture");
        assert_eq!(choices.len(), 6);
        assert_eq!(choices[0].label, "Latest");
        assert_eq!(choices[0].path, latest);
        assert_eq!(latest, sessions.join("autosaved-1/_latest.jsonl"));
        assert!(choices[1].label.starts_with("Named · "));
        assert!(choices.iter().any(|choice| choice.label == "Named · saved"));
        let paths = choices.iter().map(|c| c.path.as_path()).collect::<Vec<_>>();
        assert_ne!(paths[0], paths[1]);
        assert_eq!(seat_choices.len(), 3);
        assert_eq!(seat_choices[0].label, "Named · saved");
        assert!(seat_choices[1].label.starts_with("Autosaved · "));
        assert!(seat_choices[2].label.starts_with("Autosaved · "));
        assert_eq!(planner_choices.len(), 4);
        assert!(
            planner_choices
                .iter()
                .any(|choice| choice.label == "Named · seat-good")
        );
        assert!(
            !planner_choices
                .iter()
                .any(|choice| choice.label.contains("seat-other")
                    || choice.label.contains("seat-foreign"))
        );
    }

    #[test]
    fn local_auth_paste_precedes_stale_help_or_picker_state() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            8192,
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        queue_local_auth_secret_request(&mut state, "git".to_string(), "git auth".to_string(), tx);
        state.show_help = true;
        state.resume_request = Some(ResumeRequest::default());
        handle_paste(&mut state, "local-secret\n".to_string());
        match rx.try_recv().expect("local auth response") {
            LocalAuthSecret::Secret(secret) => assert_eq!(secret, "local-secret"),
            _ => panic!("expected local auth secret"),
        }
        assert!(state.pending_local_auth.is_none());
        assert!(state.input.is_empty());
    }

    #[test]
    fn pending_permission_paste_does_not_modify_composer() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            8192,
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "draft".to_string();
        state.cursor = state.input.len();
        let (reply, _) = std::sync::mpsc::sync_channel(1);
        queue_permission_request(
            &mut state,
            "bash".to_string(),
            serde_json::json!({"command":"pwd"}),
            reply,
        );
        handle_paste(&mut state, "not an approval".to_string());
        assert_eq!(state.input, "draft");
        assert!(state.pending_perm.is_some());
    }

    #[cfg(unix)]
    #[test]
    fn resume_git_probe_uses_exact_non_utf8_workspace_identity() {
        use std::os::unix::ffi::OsStringExt;

        let old = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/project-\xff".to_vec()));
        let new = PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/project-\xfe".to_vec()));
        assert_eq!(old.to_string_lossy(), new.to_string_lossy());
        let mut state = TuiState::new(
            "test-model".to_string(),
            8192,
            old.display().to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.sandbox_path = old.clone();
        apply_tui_message(
            &mut state,
            ToTui::ResumeLoaded {
                root: new.clone(),
                git: Some("new-branch".to_string()),
                todos: vec![],
            },
        );
        let epoch = state.git_epoch;
        apply_tui_message(
            &mut state,
            ToTui::GitSummary {
                root: old,
                epoch,
                summary: Some("old-branch".to_string()),
            },
        );
        assert_eq!(state.sandbox_path, new);
        assert_eq!(state.git_branch.as_deref(), Some("new-branch"));
    }

    #[test]
    fn resume_loaded_updates_workspace_todos_and_rejects_stale_git_probe() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            8192,
            "/old/project".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.git_refresh_in_flight = true;
        let todo = TodoItem {
            text: "restored".to_string(),
            status: TodoItemStatus::InProgress,
        };
        apply_tui_message(
            &mut state,
            ToTui::ResumeLoaded {
                root: PathBuf::from("/new/project"),
                git: Some("main".to_string()),
                todos: vec![todo],
            },
        );
        apply_tui_message(
            &mut state,
            ToTui::GitSummary {
                root: PathBuf::from("/old/project"),
                epoch: 0,
                summary: Some("stale".to_string()),
            },
        );
        apply_tui_message(
            &mut state,
            ToTui::GitSummary {
                root: PathBuf::from("/new/project"),
                epoch: 0,
                summary: Some("same-root stale".to_string()),
            },
        );
        assert_eq!(state.sandbox, "/new/project");
        assert_eq!(state.git_branch.as_deref(), Some("main"));
        assert_eq!(state.todo_items[0].text, "restored");
        assert_eq!(state.todo_progress.as_ref().map(|p| p.total), Some(1));
        assert!(!state.git_refresh_in_flight);
    }

    fn draw_backend_to_lines(width: u16, height: u16, state: &mut TuiState) -> Vec<String> {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("terminal");
        terminal
            .draw(|frame| render_backend_viewer(frame, state))
            .expect("draw backend viewer");
        let buffer = terminal.backend().buffer();
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    fn span_style_for<'a>(text: &'a Text<'a>, needle: &str) -> Option<Style> {
        text.lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .find(|span| span.content.contains(needle))
            .map(|span| span.style)
    }

    #[test]
    fn sanitize_display_text_normalizes_carriage_returns_and_controls() {
        let sanitized = sanitize_display_text("alpha\rbravo\r\ncharlie\u{0007}\tend");
        assert_eq!(sanitized, "alpha\nbravo\ncharlie\tend");
    }

    #[test]
    fn structured_slash_info_preserves_supported_sgr_and_sanitizes_controls() {
        let text = line_to_text(
            &Line_::Info("\x1b[1mHeading\x1b[0m\r\nplain\u{0007}\x1b]0;title\u{0007}".to_string()),
            80,
        );
        assert_eq!(flatten_lines(&text), vec!["Heading", "plain"]);
        let heading = span_style_for(&text, "Heading").expect("styled slash heading");
        assert!(heading.add_modifier.contains(Modifier::BOLD));
        assert!(
            !flatten_lines(&text)
                .join("\n")
                .contains(['\x1b', '\r', '\u{0007}'])
        );
    }

    #[test]
    fn user_cards_pad_body_lines_so_right_border_stays_clear() {
        let text = line_to_text(&Line_::User("- line one\n- line two".to_string()), 120);
        let lines = flatten_lines(&text);
        let body = lines
            .iter()
            .filter(|line| line.starts_with("│ "))
            .cloned()
            .collect::<Vec<_>>();
        assert!(body.len() >= 2, "body lines: {body:?}");
        assert!(
            body.iter().all(|line| line.starts_with("│ ")),
            "body lines: {body:?}"
        );
        assert!(
            body.iter()
                .all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 120),
            "body lines: {body:?}"
        );
    }

    #[test]
    fn permission_prompt_renders_two_border_lines() {
        let text = permission_prompt_text(
            "bash",
            "echo $DEXT_MODEL",
            crate::tool_policy::CommandRisk::Read,
            80,
        );
        let lines = flatten_lines(&text);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|line| line.starts_with("▌ ")));
        assert!(lines[0].contains("ask bash"));
        assert!(lines[0].contains("risk=read"));
        assert!(lines[0].contains("echo $DEXT_MODEL"));
        assert!(lines[1].contains("[y] once"));
        assert!(lines[1].contains("[a] always"));
        assert!(lines[1].contains("[n] deny"));
        assert!(!lines.iter().any(|line| line.contains("why")));
    }

    #[test]
    fn permission_prompt_border_color_tracks_tier() {
        let read = permission_prompt_text("bash", "pwd", crate::tool_policy::CommandRisk::Read, 80);
        let write = permission_prompt_text(
            "write_file",
            "src/tui.rs",
            crate::tool_policy::CommandRisk::Write,
            80,
        );
        let danger = permission_prompt_text(
            "bash",
            "sudo rm -rf /tmp/x",
            crate::tool_policy::CommandRisk::Danger,
            80,
        );

        let read_style = span_style_for(&read, "▌ ").expect("read border");
        let write_style = span_style_for(&write, "▌ ").expect("write border");
        let danger_style = span_style_for(&danger, "▌ ").expect("danger border");

        assert_eq!(read_style.fg, Some(Color::Yellow));
        assert_eq!(write_style.fg, Some(Color::Yellow));
        assert_eq!(danger_style.fg, Some(Color::Red));
    }

    #[test]
    fn input_hint_switches_to_permission_response_text() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.pending_perm = Some(PendingPermission {
            tool: "bash".to_string(),
            audit_label: "echo $DEXT_MODEL".to_string(),
            command: "echo $DEXT_MODEL".to_string(),
            risk: crate::tool_policy::CommandRisk::Read,
            tier: PermissionTier::Read,
            responder: std::sync::mpsc::sync_channel(0).0,
        });

        assert_eq!(input_hint_text(&state), "y once · a always · n deny");
    }

    #[test]
    fn busy_input_hint_is_empty() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;

        assert_eq!(input_hint_text(&state), "");
    }

    #[test]
    fn backend_output_delta_stays_out_of_transcript_and_marks_done() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        state.apply_event(AgentEvent::ToolCallStart {
            call_id: "call_backend".to_string(),
            name: "bash".to_string(),
            summary: "bash: long job".to_string(),
        });
        state.apply_event(AgentEvent::ToolOutputDelta {
            call_id: "call_backend".to_string(),
            name: "bash".to_string(),
            stream: "stdout".to_string(),
            text: "phase 1\n".to_string(),
        });
        state.apply_event(AgentEvent::ToolOutputDelta {
            call_id: "call_backend".to_string(),
            name: "bash".to_string(),
            stream: "stderr".to_string(),
            text: "warn\n".to_string(),
        });

        assert!(state.pending_insert.is_empty());
        let output = state.backend_outputs.back().expect("backend output");
        assert!(output.running);
        assert_eq!(output.summary, "bash: long job");
        assert!(output.text.contains("stdout │ phase 1"), "{}", output.text);
        assert!(output.text.contains("stderr │ warn"), "{}", output.text);

        state.apply_event(AgentEvent::ToolOutputDelta {
            call_id: "call_backend".to_string(),
            name: "bash".to_string(),
            stream: "stdout".to_string(),
            text: "partial ".to_string(),
        });
        state.apply_event(AgentEvent::ToolOutputDelta {
            call_id: "call_backend".to_string(),
            name: "bash".to_string(),
            stream: "stdout".to_string(),
            text: "line\n".to_string(),
        });
        let output = state.backend_outputs.back().expect("backend output");
        assert!(
            output.text.contains("stdout │ partial line"),
            "{}",
            output.text
        );

        state.apply_event(AgentEvent::ToolCallResult {
            call_id: "call_backend".to_string(),
            name: "bash".to_string(),
            ok: true,
            preview: "bash: long job".to_string(),
            content: "exit: 0".to_string(),
        });

        assert!(!state.backend_outputs.back().unwrap().running);
        state.apply_event(AgentEvent::ToolOutputDelta {
            call_id: "call_backend".to_string(),
            name: "bash".to_string(),
            stream: "stdout".to_string(),
            text: "late tail\n".to_string(),
        });
        let output = state.backend_outputs.back().unwrap();
        assert!(!output.running);
        assert!(
            output.text.contains("stdout │ late tail"),
            "{}",
            output.text
        );
        assert!(
            matches!(state.pending_insert.as_slice(), [Line_::Tool { name, .. }] if name == "bash")
        );
    }

    #[test]
    fn backend_output_normalizes_crlf_within_and_across_chunks() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ToolCallStart {
            call_id: "call_crlf".to_string(),
            name: "bash".to_string(),
            summary: "bash: windows output".to_string(),
        });
        state.apply_event(AgentEvent::ToolOutputDelta {
            call_id: "call_crlf".to_string(),
            name: "bash".to_string(),
            stream: "stdout".to_string(),
            text: "windows one\r\nwindows two\r".to_string(),
        });
        state.apply_event(AgentEvent::ToolOutputDelta {
            call_id: "call_crlf".to_string(),
            name: "bash".to_string(),
            stream: "stderr".to_string(),
            text: "between\n".to_string(),
        });
        state.apply_event(AgentEvent::ToolOutputDelta {
            call_id: "call_crlf".to_string(),
            name: "bash".to_string(),
            stream: "stdout".to_string(),
            text: "\nwindows three\r\n".to_string(),
        });

        let output = state.backend_outputs.back().expect("backend output");
        assert_eq!(
            output.text,
            "stdout │ windows one\nstdout │ windows two\nstderr │ between\nstdout │ windows three\n"
        );
    }

    #[test]
    fn backend_output_keeps_split_crlf_state_across_empty_delta() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ToolCallStart {
            call_id: "call_empty_crlf".to_string(),
            name: "bash".to_string(),
            summary: "bash: split windows output".to_string(),
        });
        for text in ["line one\r", "", "\nline two\r\n"] {
            state.apply_event(AgentEvent::ToolOutputDelta {
                call_id: "call_empty_crlf".to_string(),
                name: "bash".to_string(),
                stream: "stdout".to_string(),
                text: text.to_string(),
            });
        }

        let output = state.backend_outputs.back().expect("backend output");
        assert_eq!(output.text, "stdout │ line one\nstdout │ line two\n");
    }

    #[test]
    fn ctrl_b_opens_and_esc_closes_backend_viewer() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ToolCallStart {
            call_id: "call_backend".to_string(),
            name: "bash".to_string(),
            summary: "bash: long job".to_string(),
        });

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );
        assert!(state.backend_viewer_open);

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );
        assert!(!state.backend_viewer_open);
    }

    #[test]
    fn ctrl_l_opens_read_only_todo_view_without_backend_viewer() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.set_todo_items(
            todo_items_from_content(
                "► Implement the view [in_progress]\n○ Verify it [pending]\n✓ Inspect state [completed]",
            )
            .expect("todo items"),
        );
        state.agent_busy = true;

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::CONTROL),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(state.show_todos);
        assert!(!state.backend_viewer_open);
        assert!(state.agent_busy);
        let (text, title) = todo_overlay_text(&mut state, 60, 12);
        let rendered = flatten_lines(&text).join("\n");
        assert!(title.contains("3"), "{title}");
        assert!(rendered.contains("Implement the view"), "{rendered}");
        assert!(rendered.contains("Verify it"), "{rendered}");
        assert!(rendered.contains("Inspect state"), "{rendered}");

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::empty()),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );
        assert!(!state.show_todos);
        assert!(!state.backend_viewer_open);
    }

    #[test]
    fn todo_content_does_not_treat_count_phrase_inside_item_as_empty_state() {
        let items = todo_items_from_content(
            "○ Explain 0 pending, 0 in progress, 0 completed [pending]\n\n1 pending, 0 in progress, 0 completed",
        )
        .expect("todo items");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].status, TodoItemStatus::Pending);
        assert_eq!(
            items[0].text,
            "Explain 0 pending, 0 in progress, 0 completed"
        );
    }

    #[test]
    fn empty_todo_result_clears_todo_view_state() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state
            .set_todo_items(todo_items_from_content("○ old task [pending]").expect("initial todo"));
        state.set_todo_items(
            todo_items_from_content("0 pending, 0 in progress, 0 completed")
                .expect("empty todo result"),
        );

        assert!(state.todo_items.is_empty());
        assert!(state.todo_progress.is_none());
        let (text, _) = todo_overlay_text(&mut state, 40, 8);
        assert!(flatten_lines(&text).join("\n").contains("No todos yet."));
    }

    #[test]
    fn ready_input_hint_is_empty_and_help_lists_keymap() {
        let state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        assert_eq!(input_hint_text(&state), "");
        assert_eq!(
            input_editor_text(&state),
            " ❯ Type a request…   @ files · / commands"
        );

        let help = flatten_lines(&help_overlay_text(70)).join("\n");
        assert!(help.contains("Enter"), "{help}");
        assert!(help.contains("Shift+Enter / Alt+Enter"), "{help}");
        assert!(help.contains("Ctrl+O"), "{help}");
        assert!(help.contains("Ctrl+L"), "{help}");
        assert!(help.contains("Ctrl+I"), "{help}");
        assert!(help.contains("Ctrl+T"), "{help}");
        assert!(help.contains("Branch(master (dirty))"), "{help}");
    }

    #[test]
    fn pending_permission_does_not_render_live_indicator_or_busy_status() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.pending_perm = Some(PendingPermission {
            tool: "bash".to_string(),
            audit_label: "echo $DEXT_MODEL".to_string(),
            command: "echo $DEXT_MODEL".to_string(),
            risk: crate::tool_policy::CommandRisk::Read,
            tier: PermissionTier::Read,
            responder: std::sync::mpsc::sync_channel(0).0,
        });

        assert!(transcript_live_indicator_text(&state, 80).is_none());
        let rendered = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();
        assert!(!rendered.contains("awaiting permission"));
    }

    #[test]
    fn pending_permission_prompt_renders_in_viewport_not_scrollback() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.pending_perm = Some(PendingPermission {
            tool: "bash".to_string(),
            audit_label: "echo ok".to_string(),
            command: "echo ok".to_string(),
            risk: crate::tool_policy::CommandRisk::Read,
            tier: PermissionTier::Read,
            responder: std::sync::mpsc::sync_channel(0).0,
        });

        let text = pending_permission_prompt_text(&state, 78).expect("prompt text");
        let flat: String = text
            .lines
            .iter()
            .flat_map(|line| line.spans.iter())
            .map(|span| span.content.as_ref())
            .collect();
        assert!(flat.contains("ask bash"), "{flat}");
        assert!(flat.contains("echo ok"), "{flat}");
        assert!(flat.contains("[y] once"), "{flat}");

        let capped = cap_permission_prompt_lines(
            vec![
                Line::from("head"),
                Line::from("body-1"),
                Line::from("body-2"),
                Line::from("hint"),
            ],
            3,
        );
        let capped: Vec<String> = capped
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect();
        assert_eq!(capped, ["head", "body-1", "hint"]);
        assert!(cap_permission_prompt_lines(vec![Line::from("head")], 0).is_empty());
        let one_row = cap_permission_prompt_lines(
            vec![Line::from("head"), Line::from("body"), Line::from("hint")],
            1,
        );
        assert_eq!(flatten_lines(&Text::from(one_row)), ["head"]);

        for width in 1..=8 {
            let unicode_gutter = permission_prompt_text(
                "bash",
                "abcdefghij",
                crate::tool_policy::CommandRisk::Read,
                width,
            );
            assert!(
                unicode_gutter
                    .lines
                    .iter()
                    .all(|line| line.width() <= usize::from(width)),
                "permission gutter must fit {width} terminal cells: {unicode_gutter:?}"
            );
        }
    }

    #[test]
    fn shutdown_denies_queued_permission_before_agent_starts_waiting() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (responder, reply) = std::sync::mpsc::sync_channel(1);
        apply_tui_shutdown_message(
            &mut state,
            ToTui::PermissionRequest {
                name: "bash".to_string(),
                input: serde_json::json!({"command": "echo fixture"}),
                responder,
            },
        );
        assert!(matches!(reply.try_recv(), Ok(Choice::Deny)));
        assert!(state.pending_perm.is_none());
    }

    #[test]
    fn replacing_pending_permission_denies_previous_request() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (first_tx, first_rx) = std::sync::mpsc::sync_channel(1);
        let (second_tx, _second_rx) = std::sync::mpsc::sync_channel(1);
        queue_permission_request(
            &mut state,
            "bash".to_string(),
            serde_json::json!({"command": "first"}),
            first_tx,
        );
        queue_permission_request(
            &mut state,
            "bash".to_string(),
            serde_json::json!({"command": "second"}),
            second_tx,
        );

        assert!(matches!(
            first_rx.try_recv().expect("first denied"),
            Choice::Deny
        ));
        assert_eq!(
            state
                .pending_perm
                .as_ref()
                .map(|pending| pending.command.as_str()),
            Some("second")
        );
        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::PermissionResult {
                    approved: false,
                    ..
                },
                Line_::Blank
            ]
        ));
    }

    #[test]
    fn permission_flow_never_rebuilds_transcript_history() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.transcript.push(Line_::Assistant {
            text: "earlier history".to_string(),
            dim_prefix: false,
        });
        let (permission_tx, permission_rx) = std::sync::mpsc::sync_channel(1);
        queue_permission_request(
            &mut state,
            "bash".to_string(),
            serde_json::json!({"command": "echo ok"}),
            permission_tx,
        );
        assert!(state.pending_perm.is_some());
        assert!(
            state.pending_insert.is_empty(),
            "pending prompt must not enter scrollback"
        );
        assert!(!state.transcript_needs_rebuild);

        let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
        let (runtime_tx, _runtime_rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::empty()),
            &agent_tx,
            &runtime_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(matches!(
            permission_rx.try_recv().expect("choice"),
            Choice::Once
        ));
        assert!(
            !state.transcript_needs_rebuild,
            "approval decisions must not re-emit history"
        );
        assert!(matches!(
            state.pending_insert.as_slice(),
            [Line_::PermissionResult { approved: true, .. }, Line_::Blank]
        ));
    }

    #[test]
    fn security_prompts_close_noncritical_overlays() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.show_todos = true;
        state.show_help = true;
        let (permission_tx, _permission_rx) = std::sync::mpsc::sync_channel(1);
        queue_permission_request(
            &mut state,
            "bash".to_string(),
            serde_json::json!({"command": "pwd"}),
            permission_tx,
        );
        assert!(!state.show_todos);
        assert!(!state.show_help);

        state.show_todos = true;
        state.show_help = true;
        let (auth_tx, _auth_rx) = std::sync::mpsc::sync_channel(1);
        queue_local_auth_secret_request(
            &mut state,
            "git".to_string(),
            "credential required".to_string(),
            auth_tx,
        );
        assert!(!state.show_todos);
        assert!(!state.show_help);
    }

    #[test]
    fn tui_theme_override_and_background_hint_select_contrasting_palettes() {
        let dark = resolve_tui_theme(Some("dark"), Some("0;15"));
        let light = resolve_tui_theme(Some("light"), Some("15;0"));
        let detected_light = resolve_tui_theme(None, Some("0;15"));
        let detected_dark = resolve_tui_theme(None, Some("15;0"));
        let detected_dark_indexed = resolve_tui_theme(None, Some("15;235"));
        let detected_light_indexed = resolve_tui_theme(None, Some("0;255"));

        assert_eq!(dark.thinking_bg, DARK_THEME.thinking_bg);
        assert_eq!(light.thinking_bg, LIGHT_THEME.thinking_bg);
        assert_eq!(detected_light.steering_bg, LIGHT_THEME.steering_bg);
        assert_eq!(detected_dark.steering_bg, DARK_THEME.steering_bg);
        assert_eq!(detected_dark_indexed.thinking_bg, DARK_THEME.thinking_bg);
        assert_eq!(detected_light_indexed.thinking_bg, LIGHT_THEME.thinking_bg);
        assert_ne!(light.thinking_fg, dark.thinking_fg);
    }

    #[test]
    fn status_spans_do_not_render_trust_indicator() {
        let state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Always,
            ThinkingEffort::Medium,
        );
        let rendered = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();

        assert!(rendered.starts_with("● ."), "{rendered}");
        assert!(!rendered.contains("trust●"), "{rendered}");
        assert_eq!(input_border_style(&state).fg, Some(TRUST_INPUT_BORDER));
    }

    #[test]
    fn status_spans_render_branch_between_sandbox_and_model() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.provider_label = "chatgpt".to_string();
        state.api_family = "chatgpt-responses".to_string();
        state.git_branch = Some("status-branch (dirty)".to_string());

        let rendered = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();

        assert!(
            rendered.contains(". | Branch(status-branch (dirty)) │ test-model"),
            "{rendered}"
        );
        let sandbox_idx = rendered.find('.').expect("sandbox marker");
        let branch_idx = rendered
            .find("Branch(status-branch (dirty))")
            .expect("branch");
        let model_idx = rendered.find("test-model").expect("model");
        assert!(sandbox_idx < branch_idx, "{rendered}");
        assert!(branch_idx < model_idx, "{rendered}");
    }

    #[test]
    fn status_bar_keeps_full_requested_sandbox_and_branch_visible() {
        let mut state = TuiState::new(
            "gpt-5.5".to_string(),
            model_context_window("gpt-5.5"),
            "/home/fixture-user/Documents/Projects/Learn/Finance".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.provider_label = "chatgpt".to_string();
        state.api_family = "chatgpt-responses".to_string();
        state.git_branch = Some("main (dirty)".to_string());

        let sandbox = "Documents/Projects/Learn/Finance";
        let lines = draw_to_lines(100, 20, &mut state);
        let line = lines
            .iter()
            .find(|line| line.contains(sandbox))
            .unwrap_or_else(|| panic!("sandbox not visible: {lines:?}"));
        assert!(line.contains(sandbox), "{line}");
        assert!(!line.contains("~/Documents/Projects/Le…"), "{line}");
        assert!(line.contains(" | Branch(Main (dirty)) │ GPT-5.5"), "{line}");
        assert!(
            line.find("Branch(Main (dirty))").unwrap() < line.find("GPT-5.5").unwrap(),
            "{line}"
        );
    }

    #[test]
    fn status_bar_shows_selected_pro_mode_without_cluttering_standard() {
        let mut state = TuiState::new(
            "gpt-5.6-sol".to_string(),
            model_context_window("gpt-5.6-sol"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Max,
        );
        let standard = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();
        assert!(standard.contains("max"), "{standard}");
        assert!(!standard.contains("/pro"), "{standard}");

        state.reasoning_mode = ReasoningMode::Pro;
        let pro = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();
        assert!(pro.contains("max/pro"), "{pro}");
    }

    #[test]
    fn approval_profile_changed_updates_trust_input_border() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let rendered = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();
        assert!(!rendered.contains("trust●"), "{rendered}");
        assert_eq!(input_border_style(&state).fg, Some(Color::DarkGray));

        state.apply_event(AgentEvent::ApprovalProfileChanged {
            profile: ApprovalProfile::Always,
        });
        let rendered = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();
        assert!(!rendered.contains("trust●"), "{rendered}");
        assert_eq!(input_border_style(&state).fg, Some(TRUST_INPUT_BORDER));

        state.apply_event(AgentEvent::ApprovalProfileChanged {
            profile: ApprovalProfile::Ask,
        });
        let rendered = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();
        assert!(!rendered.contains("trust●"), "{rendered}");
        assert_eq!(input_border_style(&state).fg, Some(Color::DarkGray));
    }

    #[test]
    fn agent_active_elapsed_formats_clock_scale_durations() {
        assert_eq!(format_agent_active_elapsed(Duration::from_secs(7)), "7s");
        assert_eq!(
            format_agent_active_elapsed(Duration::from_secs(7 * 60 + 5)),
            "7m 05s"
        );
        assert_eq!(
            format_agent_active_elapsed(Duration::from_secs(3600 + 7 * 60 + 59)),
            "1h 07m"
        );
    }

    #[test]
    fn agent_active_elapsed_pauses_while_idle_and_accumulates_busy_time() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let start = Instant::now();

        assert_eq!(
            agent_active_elapsed_at(&state, start + Duration::from_secs(30)),
            Duration::ZERO
        );
        state.set_agent_busy_at(true, start + Duration::from_secs(30));
        assert_eq!(
            agent_active_elapsed_at(&state, start + Duration::from_secs(42)),
            Duration::from_secs(12)
        );
        state.set_agent_busy_at(false, start + Duration::from_secs(42));
        assert_eq!(
            agent_active_elapsed_at(&state, start + Duration::from_secs(90)),
            Duration::from_secs(12)
        );
        state.set_agent_busy_at(true, start + Duration::from_secs(90));
        assert_eq!(
            agent_active_elapsed_at(&state, start + Duration::from_secs(95)),
            Duration::from_secs(17)
        );
    }

    #[test]
    fn status_bar_keeps_agent_active_clock_at_right_edge() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_active_elapsed = Duration::from_secs(3600 + 7 * 60);
        state.agent_busy = true;

        let lines = draw_to_lines(80, 20, &mut state);
        let status = lines
            .iter()
            .find(|line| line.contains("1h 07m"))
            .expect("status clock");
        assert!(status.ends_with("1h 07m"), "{status:?}");
        assert!(status.contains("test-model"), "{status:?}");
    }

    #[test]
    fn status_bar_hides_active_clock_while_idle() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_active_elapsed = Duration::from_secs(12);

        let lines = draw_to_lines(80, 20, &mut state);
        assert!(lines.iter().all(|line| !line.ends_with("12s")), "{lines:?}");
        assert_eq!(agent_active_elapsed_label(&state), None);
    }

    #[test]
    fn todo_progress_battery_tracks_short_lists_and_caps_long_lists() {
        for (total, completed, expected) in [
            (1, 0, "□"),
            (4, 3, "■■■□"),
            (8, 1, "■□□□□□□"),
            (20, 1, "■□□□□□□"),
            (20, 15, "■■■■■□□"),
            (20, 19, "■■■■■■□"),
            (20, 20, "■■■■■■■"),
            (usize::MAX, usize::MAX - 1, "■■■■■■□"),
        ] {
            let progress = TodoProgress {
                total,
                completed,
                in_progress: 0,
                active: None,
            };
            let (filled, cells) = todo_progress_battery(&progress, 7);
            let rendered = format!(
                "{}{}",
                "■".repeat(filled),
                "□".repeat(cells.saturating_sub(filled))
            );
            assert_eq!(rendered, expected, "{completed}/{total}");
        }
    }

    #[test]
    fn live_todo_detail_renders_capped_progress_battery() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.todo_progress = Some(TodoProgress {
            total: 7,
            completed: 3,
            in_progress: 1,
            active: Some("polish backend viewer".to_string()),
        });

        let text = transcript_live_indicator_text(&state, 100).expect("live indicator");
        let lines = flatten_lines(&text);
        assert!(lines[1].contains("Todos 3/7 ■■■□□□□"), "{lines:?}");
        assert!(
            lines[1].contains("Active: polish backend viewer"),
            "{lines:?}"
        );
    }

    #[test]
    fn live_todo_detail_sanitizes_active_task_to_one_line() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.todo_progress = Some(TodoProgress {
            total: 3,
            completed: 1,
            in_progress: 1,
            active: Some("polish\nspoofed\t\x1b[31mred".to_string()),
        });

        let text = transcript_live_indicator_text(&state, 100).expect("live indicator");
        let lines = flatten_lines(&text);
        assert_eq!(lines[1], "  ↳ Todos 1/3 ■□□ · Active: polish spoofed red");
        assert!(!lines[1].contains(['\n', '\r', '\t', '\x1b']));
    }

    #[test]
    fn backend_viewer_matches_main_tui_and_styles_stream_lanes() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_active_elapsed = Duration::from_secs(3600 + 7 * 60);
        state.agent_busy = true;
        state.apply_event(AgentEvent::ToolCallStart {
            call_id: "call_viewer".to_string(),
            name: "bash".to_string(),
            summary: "bash: cargo test --release".to_string(),
        });
        state.apply_event(AgentEvent::ToolOutputDelta {
            call_id: "call_viewer".to_string(),
            name: "bash".to_string(),
            stream: "stdout".to_string(),
            text: "tests passed\n".to_string(),
        });
        state.apply_event(AgentEvent::ToolOutputDelta {
            call_id: "call_viewer".to_string(),
            name: "bash".to_string(),
            stream: "stderr".to_string(),
            text: "warning\n".to_string(),
        });

        let lines = draw_backend_to_lines(100, 24, &mut state);
        let joined = lines.join("\n");
        for anchor in [
            "dext · backend viewer",
            "Active 1h 07m",
            "bash: cargo test --release",
            "output · #0.1 · running",
            "stdout │ tests passed",
            "stderr │ warning",
            "Esc/q close",
            "Tab/Shift+Tab switch command",
        ] {
            assert!(joined.contains(anchor), "missing {anchor:?}: {joined}");
        }

        let stdout = Text::from(backend_output_line("stdout │ ok"));
        let stderr = Text::from(backend_output_line("stderr │ warning"));
        assert_eq!(
            span_style_for(&stdout, "stdout").unwrap().fg,
            Some(Color::Cyan)
        );
        assert_eq!(
            span_style_for(&stderr, "stderr").unwrap().fg,
            Some(Color::Yellow)
        );
        assert_eq!(
            span_style_for(&stderr, "warning").unwrap().fg,
            Some(Color::LightRed)
        );
    }

    #[test]
    fn backend_viewer_renders_at_narrow_supported_width() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ToolCallStart {
            call_id: "call_narrow_viewer".to_string(),
            name: "bash".to_string(),
            summary: "bash: narrow output".to_string(),
        });
        let lines = draw_backend_to_lines(60, 12, &mut state);
        assert_eq!(lines.len(), 12);
        assert!(
            lines.iter().any(|line| line.contains("backend viewer")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("output")),
            "{lines:?}"
        );
    }

    #[test]
    fn live_indicator_keeps_status_and_caps_detail_rows() {
        let lines = cap_live_indicator_lines(
            vec![
                Line::from("status"),
                Line::from("one"),
                Line::from("two"),
                Line::from("three"),
                Line::from("four"),
                Line::from("five"),
            ],
            5,
            "  …",
        );
        let rendered = Text::from(lines);
        assert_eq!(
            flatten_lines(&rendered),
            vec!["status", "  …", "three", "four", "five"]
        );
    }

    #[test]
    fn transcript_live_indicator_preserves_status_first_without_active_answer() {
        let mut state = answer_test_state();
        state.stream_started_at = Some(Instant::now() - Duration::from_secs(12));
        state.streaming_text = "first line\nfinal streamed line".into();
        assert!(state.active_answer.is_none());
        let text = transcript_live_indicator_text(&state, 80).unwrap();
        let lines = flatten_lines(&text);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("Responding") && lines[0].contains("12s"));
        assert!(lines[1].contains("final streamed line"));
    }

    #[test]
    fn transcript_live_indicator_keeps_active_answer_below_status() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.frame_count = 1;
        state.stream_started_at = Some(Instant::now() - Duration::from_secs(12));
        state.apply_event(AgentEvent::TextDelta(
            "first line\nfinal streamed line".into(),
        ));

        let text = transcript_live_indicator_text(&state, 80).expect("live indicator");
        let lines = flatten_lines(&text);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("final streamed line"))
        );
        assert!(lines.first().unwrap().contains("Responding"), "{lines:?}");
        assert!(lines.first().unwrap().contains("12s"), "{lines:?}");
        let footer = flatten_lines(&Text::from(Line::from(status_spans(&state)))).join("\n");
        assert!(!footer.contains("Responding"), "{footer}");
    }

    #[test]
    fn live_indicator_keeps_standard_legacy_redaction_and_enhances_frugal() {
        let mut standard = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        standard.agent_busy = true;
        standard.apply_event(AgentEvent::TextDelta("to=".to_string()));
        standard.apply_event(AgentEvent::TextDelta(
            "functions.bash {\"command\":\"cargo test\"}".to_string(),
        ));
        let text = transcript_live_indicator_text(&standard, 80).expect("live indicator");
        let lines = flatten_lines(&text);
        assert!(
            lines.iter().any(|line| line.contains("tool call redacted")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .all(|line| !line.contains("functions.bash") && !line.contains("cargo test")),
            "{lines:?}"
        );

        let mut frugal = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        frugal.agent_busy = true;
        frugal.context_mode = ContextMode::Frugal;
        frugal.apply_event(AgentEvent::TextDelta("to=".to_string()));
        frugal.apply_event(AgentEvent::TextDelta(
            "functions.bash {\"command\":\"cargo test\"}".to_string(),
        ));
        let text = transcript_live_indicator_text(&frugal, 80).expect("live indicator");
        let lines = flatten_lines(&text);
        assert!(
            lines.iter().any(|line| line.contains("tool call redacted")),
            "raw protocol should be hidden from frugal live UI: {lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.contains("to=")
                && !line.contains("functions.bash")
                && !line.contains("cargo test")),
            "{lines:?}"
        );
    }

    #[test]
    fn assistant_text_block_keeps_standard_legacy_payload_and_redacts_frugal_payload() {
        let mut standard = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        standard.apply_event(AgentEvent::TextBlockComplete(
            "to=functions.bash\n{\n  \"command\": \"cargo test\"\n}\nDone".to_string(),
        ));

        let Line_::AnswerPart { text, .. } =
            standard.pending_insert.last().expect("assistant line")
        else {
            panic!("expected assistant line");
        };
        assert!(text.contains("tool call redacted"), "{text}");
        assert!(text.contains("\"command\""), "{text}");
        assert!(text.contains("cargo test"), "{text}");

        let mut frugal = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        frugal.context_mode = ContextMode::Frugal;
        frugal.apply_event(AgentEvent::TextBlockComplete(
            "to=functions.bash\n{\n  \"command\": \"cargo test\"\n}\nDone".to_string(),
        ));

        let Line_::AnswerPart { text, .. } = frugal.pending_insert.last().expect("assistant line")
        else {
            panic!("expected assistant line");
        };
        assert!(text.contains("tool call redacted"), "{text}");
        assert!(text.contains("Done"), "{text}");
        assert!(!text.contains("to=functions"), "{text}");
        assert!(!text.contains("\"command\""), "{text}");
        assert!(!text.contains("cargo test"), "{text}");
    }

    #[test]
    fn assistant_text_block_redacts_multiline_raw_tool_protocol_payload_in_frugal() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.context_mode = ContextMode::Frugal;

        state.apply_event(AgentEvent::TextBlockComplete(
            "to=functions.bash\n{\n  \"command\": \"cargo test\"\n}\nDone".to_string(),
        ));

        let Line_::AnswerPart { text, .. } = state.pending_insert.last().expect("assistant line")
        else {
            panic!("expected assistant line");
        };
        assert!(text.contains("tool call redacted"), "{text}");
        assert!(text.contains("Done"), "{text}");
        assert!(!text.contains("to=functions"), "{text}");
        assert!(!text.contains("\"command\""), "{text}");
        assert!(!text.contains("cargo test"), "{text}");
    }

    #[test]
    fn inspector_keeps_standard_legacy_payload_and_redacts_frugal_payload() {
        let mut standard = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        standard.apply_thinking_delta(
            "to=functions.bash\n{\n  \"command\": \"cargo test\"\n}".to_string(),
        );

        let text = inspector_lines(&standard, 100, 20);
        let joined = flatten_lines(&text).join("\n");
        assert!(joined.contains("command"), "{joined}");
        assert!(joined.contains("cargo test"), "{joined}");

        let mut frugal = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        frugal.context_mode = ContextMode::Frugal;
        frugal.apply_thinking_delta(
            "to=functions.bash\n{\n  \"command\": \"cargo test\"\n}".to_string(),
        );
        let text = inspector_lines(&frugal, 100, 20);
        let joined = flatten_lines(&text).join("\n");
        assert!(joined.contains("tool call redacted"), "{joined}");
        assert!(!joined.contains("to=functions"), "{joined}");
        assert!(!joined.contains("cargo test"), "{joined}");
    }

    #[test]
    fn inspector_thinking_tail_matches_full_render_at_all_widths() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_thinking_delta("old thinking line\n".repeat(100));
        state.apply_thinking_delta(
            "\nlast sealed line with 界 and wrapping\nopen tail with several words".to_string(),
        );
        let active = state.active_thinking.as_ref().unwrap();
        let open = active.open_units();
        for width in [8u16, 20, 80] {
            let mut expected = active
                .units
                .iter()
                .chain(open.iter())
                .flat_map(|unit| render_thinking_unit(&unit.text, unit.section_start, width - 2))
                .collect::<Vec<_>>();
            expected.drain(..expected.len().saturating_sub(THINKING_DETAIL_MAX_ROWS));
            let actual = inspector_lines(&state, width, 30);
            let start = actual
                .lines
                .iter()
                .position(|line| line.to_string() == "Thinking")
                .unwrap()
                + 1;
            assert_eq!(&actual.lines[start..start + expected.len()], expected);
        }
    }

    #[test]
    fn inspector_thinking_uses_bullets_without_an_inner_lane() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_thinking_delta("**First group**\n\n**Second group**".to_string());

        let text = inspector_lines(&state, 80, 20);
        let lines = flatten_lines(&text);
        let thinking = lines
            .iter()
            .skip_while(|line| line.as_str() != "Thinking")
            .skip(1)
            .take_while(|line| !line.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(thinking, vec!["• First group", "• Second group"]);
        assert!(thinking.iter().all(|line| !line.contains('│')));
    }

    #[test]
    fn status_spans_hide_frugal_context_mode_label() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        state.context_mode = ContextMode::Frugal;
        let joined = flatten_lines(&Text::from(Line::from(status_spans(&state)))).join("\n");
        assert!(!joined.contains("frugal"), "{joined}");
    }

    #[test]
    fn todo_progress_surfaces_active_task_without_rolling_activity() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.todo_progress = todo_progress_from_content(
            "✓ done [completed]\n► improve live indicator [in_progress]\n○ wait [pending]\n",
        );

        let text = transcript_live_indicator_text(&state, 80).expect("live indicator");
        let lines = flatten_lines(&text);
        assert_eq!(
            lines[1],
            "  ↳ Todos 1/3 ■□□ · Active: improve live indicator"
        );
    }

    #[test]
    fn live_indicator_prefers_rolling_activity_over_todo_count() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.todo_progress = todo_progress_from_content(
            "► improve live indicator [in_progress]\n○ verify [pending]\n",
        );
        state.apply_thinking_delta("considering options\nchoosing display priority".to_string());

        let text = transcript_live_indicator_text(&state, 80).expect("live indicator");
        let lines = flatten_lines(&text);
        assert!(lines[1].contains("choosing display priority"), "{lines:?}");
        assert!(!lines[1].contains("todos done"), "{lines:?}");
    }

    #[test]
    fn transcript_live_indicator_shows_tool_summary_when_no_stream_text() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.live_tools.push(LiveTool {
            call_id: "call-1".to_string(),
            call_tag: "#1.1".to_string(),
            name: "bash".to_string(),
            summary: "bash: cargo test --release".to_string(),
            running: true,
            started: Some(Instant::now() - Duration::from_secs(5)),
            phase: None,
        });

        let text = transcript_live_indicator_text(&state, 80).expect("live indicator");
        let lines = flatten_lines(&text);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("Running bash"));
        assert!(lines[0].contains("5s"));
        assert!(lines[1].contains("cargo test --release"));
    }

    #[test]
    fn rg_long_lines_are_middle_truncated_before_wrapping() {
        let line = format!("src/app.css:12:{}MATCH{}", "a".repeat(300), "z".repeat(300));
        let truncated = middle_truncate_rg_line(&line, 120);
        assert!(truncated.starts_with("src/app.css:12:"), "{truncated}");
        assert!(truncated.contains(" … "), "{truncated}");
        assert!(truncated.ends_with(&"z".repeat(58)), "{truncated}");
        assert!(text_width(&truncated) <= 120, "{truncated}");
    }

    #[test]
    fn turn_tool_summary_breakdown_is_exhaustive_and_singularizes() {
        let counts = HashMap::from([
            ("read_file".to_string(), 40),
            ("read_symbol".to_string(), 3),
            ("rg".to_string(), 20),
            ("fd".to_string(), 4),
            ("edit_file".to_string(), 8),
            ("multi_edit".to_string(), 1),
            ("bash".to_string(), 20),
            ("write_file".to_string(), 1),
            ("git_diff".to_string(), 6),
            ("git_status".to_string(), 1),
            ("git_log".to_string(), 2),
            ("git_commit".to_string(), 1),
            ("todo_read".to_string(), 2),
            ("todo_write".to_string(), 3),
            ("jq".to_string(), 1),
            ("http".to_string(), 2),
            ("mystery".to_string(), 1),
        ]);

        let (total, summary) = turn_tool_summary(&counts).expect("summary");

        assert_eq!(total, 116);
        assert!(summary.contains("43 reads"), "{summary}");
        assert!(summary.contains("20 searches"), "{summary}");
        assert!(summary.contains("4 finds"), "{summary}");
        assert!(summary.contains("9 edits"), "{summary}");
        assert!(summary.contains("20 commands"), "{summary}");
        assert!(summary.contains("1 write"), "{summary}");
        assert!(summary.contains("10 git ops"), "{summary}");
        assert!(summary.contains("5 todo ops"), "{summary}");
        assert!(summary.contains("1 data op"), "{summary}");
        assert!(summary.contains("2 requests"), "{summary}");
        assert!(summary.contains("1 other call"), "{summary}");
    }

    #[test]
    fn turn_end_uses_same_total_as_displayed_breakdown() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::TurnStart);
        for (idx, tool) in [
            "read_file",
            "read_symbol",
            "rg",
            "fd",
            "edit_file",
            "multi_edit",
            "bash",
            "write_file",
            "git_diff",
            "git_status",
            "git_log",
            "git_commit",
            "todo_read",
            "todo_write",
            "jq",
            "awk",
            "csvkit",
            "http",
            "unknown_tool",
        ]
        .iter()
        .enumerate()
        {
            state.apply_event(AgentEvent::ToolCallResult {
                call_id: format!("call-{idx}"),
                name: tool.to_string(),
                ok: true,
                preview: String::new(),
                content: String::new(),
            });
        }

        state.apply_event(AgentEvent::TurnEnd {
            usage: Usage::default(),
            failed: false,
        });

        let summary = state
            .pending_insert
            .iter()
            .rev()
            .find_map(|line| match line {
                Line_::Info(msg) if msg.starts_with("19 tools · ") => Some(msg.as_str()),
                _ => None,
            })
            .expect("turn summary");
        assert!(summary.starts_with("19 tools · "), "{summary}");
        assert!(summary.contains("1 search"), "{summary}");
        assert!(summary.contains("1 find"), "{summary}");
        assert!(summary.contains("1 write"), "{summary}");
        assert!(summary.contains("4 git ops"), "{summary}");
        assert!(summary.contains("2 todo ops"), "{summary}");
        assert!(summary.contains("3 data ops"), "{summary}");
        assert!(summary.contains("1 request"), "{summary}");
        assert!(summary.contains("1 other call"), "{summary}");
        assert!(summary.contains(" · no errors"), "{summary}");
    }

    #[test]
    fn failed_turn_end_counts_provider_error_in_tool_summary() {
        let mut state = TuiState::new(
            "gpt-5.6-sol".to_string(),
            model_context_window("gpt-5.6-sol"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::TurnStart);
        state.apply_event(AgentEvent::ToolCallResult {
            call_id: "call-1".to_string(),
            name: "http".to_string(),
            ok: true,
            preview: "GET service status".to_string(),
            content: "ok".to_string(),
        });
        state.apply_event(AgentEvent::TurnEnd {
            usage: Usage::default(),
            failed: true,
        });

        let summary = state
            .pending_insert
            .iter()
            .find_map(|line| match line {
                Line_::Info(message) if message.starts_with("1 tool · ") => Some(message),
                _ => None,
            })
            .expect("turn summary");
        assert!(summary.contains(" · 1 error · "), "{summary}");
        assert!(!summary.contains("no errors"), "{summary}");
    }

    #[test]
    fn completed_thinking_is_visible_by_default_before_next_event() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        state.apply_event(AgentEvent::ThinkingDelta(
            "I need to inspect the implementation".to_string(),
        ));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "I need to inspect the implementation before using tools".to_string(),
        ));
        state.apply_event(AgentEvent::ToolCallResult {
            call_id: "call_1".to_string(),
            name: "rg".to_string(),
            ok: true,
            preview: "rg: thinking".to_string(),
            content: "matched line".to_string(),
        });

        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::ThinkingUnit { .. },
                Line_::ThinkingGap { .. },
                Line_::Tool { name, .. }
            ] if name == "rg"
        ));
    }

    #[test]
    fn inserts_blank_between_thinking_history_and_next_tool() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "thinking history".to_string(),
        ));
        state.apply_event(AgentEvent::ToolCallResult {
            call_id: "call_1".to_string(),
            name: "read_symbol".to_string(),
            ok: true,
            preview: "read_symbol: src/main.rs".to_string(),
            content: "line".to_string(),
        });

        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::ThinkingUnit { .. },
                Line_::ThinkingGap { .. },
                Line_::Tool { name, .. }
            ] if name == "read_symbol"
        ));
        assert_eq!(
            flatten_lines(&line_to_text(&Line_::Blank, 80)),
            vec![String::new()]
        );
    }

    #[test]
    fn inserts_blank_between_tool_and_next_completed_thinking() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        state.apply_event(AgentEvent::ToolCallResult {
            call_id: "call_1".to_string(),
            name: "bash".to_string(),
            ok: true,
            preview: "bash: echo ok".to_string(),
            content: "exit: 0".to_string(),
        });
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "Considering the next step".to_string(),
        ));

        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::Tool { name, .. },
                Line_::ThinkingGap { .. },
                Line_::ThinkingUnit { .. }
            ] if name == "bash"
        ));
    }

    #[test]
    fn steering_delivered_label_starts_with_capitalized_queued() {
        let text = steering_delivered_text_for_test(1, "Capitalize acknowledgement", 80);
        assert_eq!(
            flatten_lines(&text),
            vec!["↳ Queued for next response: 1 message — Capitalize acknowledgement"]
        );
    }

    #[test]
    fn objective_phase_stay_compact_before_next_work_block() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.queue(Line_::Info(
            "[objective: inspect recent changes | checkpoints: verify outcome]".to_string(),
        ));
        state.queue(Line_::Info(
            "[phase:discover] validate one representative source item before scaling".to_string(),
        ));
        state.queue(thinking_line(
            "Planning git status and log inspection".to_string(),
        ));

        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::Info(_),
                Line_::Info(_),
                Line_::ThinkingGap { .. },
                Line_::ThinkingUnit { .. }
            ]
        ));
    }

    #[test]
    fn objective_without_phase_is_separated_from_next_work_block() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.queue(Line_::Info(
            "[objective: inspect recent changes | checkpoints: verify outcome]".to_string(),
        ));
        state.queue(thinking_line(
            "Planning git status and log inspection".to_string(),
        ));

        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::Info(_),
                Line_::ThinkingGap { .. },
                Line_::ThinkingUnit { .. }
            ]
        ));
    }

    #[test]
    fn steering_input_has_no_leading_blank_and_one_trailing_blank() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.queue(tool_line(
            "call_1",
            "rg",
            "rg: steering spacing",
            Some(true),
            "match",
        ));
        state.queue(Line_::Steering("Tighten transcript spacing".to_string()));

        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::Tool { .. },
                Line_::Steering(message),
                Line_::Blank
            ] if message == "Tighten transcript spacing"
        ));
    }

    #[test]
    fn resolved_approval_has_one_blank_before_next_block() {
        for (key, approved) in [('y', true), ('n', false)] {
            let mut state = TuiState::new(
                "test-model".to_string(),
                model_context_window("test-model"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            let (permission_tx, permission_rx) = std::sync::mpsc::sync_channel(1);
            state.pending_perm = Some(PendingPermission {
                tool: "bash".to_string(),
                audit_label: "echo ok".to_string(),
                command: "echo ok".to_string(),
                risk: crate::tool_policy::CommandRisk::Read,
                tier: PermissionTier::Read,
                responder: permission_tx,
            });
            let (agent_tx, _agent_rx) = tokio::sync::mpsc::unbounded_channel();
            let (runtime_tx, _runtime_rx) = tokio::sync::mpsc::unbounded_channel();
            let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
            let interrupt = Arc::new(AtomicBool::new(false));

            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Char(key), KeyModifiers::empty()),
                &agent_tx,
                &runtime_tx,
                &steering_tx,
                &interrupt,
            );
            state.queue(tool_line(
                "call_1",
                "bash",
                "bash: echo ok",
                Some(true),
                "ok",
            ));

            let permission_response = permission_rx.try_recv().expect("permission response");
            assert!(matches!(
                (permission_response, approved),
                (Choice::Once, true) | (Choice::Deny, false)
            ));
            assert!(matches!(
                state.pending_insert.as_slice(),
                [
                    Line_::PermissionResult {
                        approved: result,
                        ..
                    },
                    Line_::Blank,
                    Line_::Tool { .. }
                ] if *result == approved
            ));
        }
    }

    #[test]
    fn inserts_one_blank_after_steering_queue_before_next_transcript_block() {
        let next_blocks = [
            thinking_line("Planning the next step".to_string()),
            tool_line("call_1", "rg", "rg: steering spacing", Some(true), "match"),
            Line_::Assistant {
                text: "Applied the queued update.".to_string(),
                dim_prefix: false,
            },
        ];

        for next in next_blocks {
            let mut state = TuiState::new(
                "test-model".to_string(),
                model_context_window("test-model"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            state.queue(Line_::SteeringDelivered {
                messages: 1,
                preview: "Tighten transcript spacing".to_string(),
            });
            state.queue(next);

            assert_eq!(state.pending_insert.len(), 3);
            assert!(matches!(
                state.pending_insert.as_slice(),
                [
                    Line_::SteeringDelivered { .. },
                    Line_::Blank | Line_::ThinkingGap { .. },
                    _
                ]
            ));
        }
    }

    #[test]
    fn live_thinking_keeps_one_blank_after_steering_queue() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(6),
            },
        )
        .expect("terminal");
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.queue(Line_::SteeringDelivered {
            messages: 1,
            preview: "Tighten transcript spacing".to_string(),
        });
        let width = current_transcript_pane_width(&mut terminal, &state).expect("pane width");
        flush_pending_insert(&mut terminal, &mut state, width).expect("flush steering queue");
        state.apply_thinking_delta("Planning inspection of response rendering".to_string());

        terminal
            .draw(|frame| render_transcript(frame, &mut state, frame.area()))
            .expect("draw transcript");

        assert_eq!(state.live_indicator_lines, 3);
        let live = state.live_indicator_text.as_ref().expect("live indicator");
        assert!(
            flatten_lines(live)
                .join("\n")
                .contains("Planning inspection")
        );
    }

    #[test]
    fn tool_advisory_stays_with_tool_and_separates_next_block() {
        let next_blocks = [
            thinking_line("Planning the next step".to_string()),
            tool_line("call_2", "rg", "rg: next check", Some(true), "match"),
            Line_::Assistant {
                text: "Continuing after the advisory.".to_string(),
                dim_prefix: false,
            },
        ];

        for next in next_blocks {
            let mut state = TuiState::new(
                "test-model".to_string(),
                model_context_window("test-model"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            state.queue(tool_line(
                "call_1",
                "read_symbol",
                "read_symbol: phase_status_text",
                Some(false),
                "symbol not found",
            ));
            state.apply_event(AgentEvent::Warn(
                "read_symbol expects the exact symbol name, not a declaration".to_string(),
            ));
            assert!(matches!(
                state.pending_insert.as_slice(),
                [Line_::Tool { name, .. }, Line_::Warn(advisory)]
                    if name == "read_symbol" && advisory.starts_with("read_symbol expects")
            ));

            state.queue(next);

            assert!(matches!(
                state.pending_insert.as_slice(),
                [
                    Line_::Tool { name, .. },
                    Line_::Warn(advisory),
                    Line_::Blank | Line_::ThinkingGap { .. },
                    _
                ] if name == "read_symbol" && advisory.starts_with("read_symbol expects")
            ));
        }
    }

    #[test]
    fn checkpoint_warnings_preserve_busy_composer_at_multiple_widths() {
        let mut state = TuiState::new(
            "test-model".into(),
            8192,
            ".".into(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.input = "Draft stays here".into();
        state.cursor = 5;
        let warning = "[checkpoint] retention warning: skip malformed checkpoint sidecar entry: /repo/.dext/checkpoints/.manifest.txt.tmp-123-456";
        state.apply_event(AgentEvent::Warn(warning.into()));
        assert!(matches!(state.pending_insert.as_slice(), [Line_::Warn(text)] if text == warning));
        for width in [38, 80, 120] {
            let area = Rect::new(0, 0, width, 24);
            let input_area = compute_layout(area, &state).input_area;
            let lines = draw_to_lines(width, 24, &mut state);
            let composer =
                lines[usize::from(input_area.y)..usize::from(input_area.bottom())].join("\n");
            assert!(composer.contains("Draft stays here"), "{composer}");
            assert!(!composer.contains("checkpoint"), "{composer}");
            assert_eq!(state.input, "Draft stays here");
            assert_eq!(state.cursor, 5);
        }
    }

    #[test]
    fn consecutive_warnings_stay_grouped_across_flushes() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let backend = TestBackend::new(80, 12);
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(6),
            },
        )
        .expect("terminal");
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let width = current_transcript_pane_width(&mut terminal, &state).expect("pane width");

        state.apply_event(AgentEvent::Warn("first warning".to_string()));
        flush_pending_insert(&mut terminal, &mut state, width).expect("flush first warning");
        state.apply_event(AgentEvent::Warn("second warning".to_string()));
        flush_pending_insert(&mut terminal, &mut state, width).expect("flush second warning");
        state.queue(thinking_line("Continuing after warnings".to_string()));
        flush_pending_insert(&mut terminal, &mut state, width).expect("flush next block");

        assert!(matches!(
            state.transcript.as_slice(),
            [
                Line_::Warn(first),
                Line_::Warn(second),
                Line_::ThinkingGap { .. },
                Line_::ThinkingUnit { .. }
            ] if first == "first warning" && second == "second warning"
        ));
    }

    #[test]
    fn runtime_control_advisory_separates_next_block() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::Warn(
            "[runtime control] current provider stream stopped".to_string(),
        ));
        state.queue(thinking_line("Restarting with updated runtime".to_string()));

        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::Warn(advisory),
                Line_::ThinkingGap { .. },
                Line_::ThinkingUnit { .. }
            ] if advisory.starts_with("[runtime control]")
        ));
    }

    #[test]
    fn transcript_blocks_insert_single_blank_rows() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::ThinkingBlockComplete("one".to_string()));
        state.apply_event(AgentEvent::ThinkingBlockComplete("two".to_string()));
        state.apply_event(AgentEvent::ToolCallResult {
            call_id: "call_1".to_string(),
            name: "rg".to_string(),
            ok: true,
            preview: "rg: needle".to_string(),
            content: "match".to_string(),
        });
        state.apply_event(AgentEvent::TextBlockComplete("done".to_string()));

        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::ThinkingUnit { .. },
                Line_::ThinkingGap { .. },
                Line_::ThinkingUnit { .. },
                Line_::ThinkingGap { .. },
                Line_::Tool { .. },
                Line_::AnswerGap { .. },
                Line_::AnswerPart { .. }
            ]
        ));
        assert_eq!(
            state
                .pending_insert
                .iter()
                .filter(|line| matches!(
                    line,
                    Line_::Blank | Line_::ThinkingGap { .. } | Line_::AnswerGap { .. }
                ))
                .count(),
            3
        );
    }

    #[test]
    fn completed_thinking_can_be_hidden() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.verbose = false;

        state.apply_event(AgentEvent::ThinkingDelta(
            "I need to inspect the implementation".to_string(),
        ));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "I need to inspect the implementation before using tools".to_string(),
        ));
        state.apply_event(AgentEvent::ToolCallResult {
            call_id: "call_1".to_string(),
            name: "rg".to_string(),
            ok: true,
            preview: "rg: thinking".to_string(),
            content: "matched line".to_string(),
        });

        assert!(matches!(
            state.pending_insert.as_slice(),
            [Line_::Tool { name, .. }] if name == "rg"
        ));
        assert!(state.streaming_thinking.is_empty());
    }

    #[test]
    fn thinking_units_render_section_bullets() {
        let units = [
            thinking_line("**Planning HTTP pivot and verification**"),
            thinking_line("**Analyzing service control and stale props handling**"),
            thinking_line("**Reviewing CMake dist handling and UI polling**"),
        ];
        let lines = units
            .iter()
            .flat_map(|unit| flatten_lines(&line_to_text(unit, 80)))
            .collect::<Vec<_>>();

        assert_eq!(
            lines,
            vec![
                "• Planning HTTP pivot and verification",
                "• Analyzing service control and stale props handling",
                "• Reviewing CMake dist handling and UI polling",
            ]
        );
    }

    #[test]
    fn thinking_rows_fit_tiny_widths() {
        for width in 1..=8 {
            let text = line_to_text(&thinking_line("界 abcdefghij"), width);
            let lines = flatten_lines(&text);
            assert!(
                lines
                    .iter()
                    .all(|line| unicode_width::UnicodeWidthStr::width(line.as_str())
                        <= width as usize),
                "width {width}: {lines:?}"
            );
        }
    }

    #[test]
    fn thinking_block_wraps_inside_available_width() {
        let text = line_to_text(
            &thinking_line("**Logging decisions and findings** ".repeat(12)),
            32,
        );
        let lines = flatten_lines(&text);
        assert!(lines.len() > 1, "thinking block should wrap: {lines:?}");
        assert!(
            lines
                .iter()
                .all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 32),
            "thinking block lines must stay inside transcript width: {lines:?}"
        );
        assert!(
            lines.iter().skip(1).all(|line| line.starts_with("  ")),
            "wrapped thinking lines should align under the bullet text: {lines:?}"
        );
    }

    #[test]
    fn transcript_render_width_reserves_guard_column() {
        assert_eq!(transcript_render_width(0), 1);
        assert_eq!(transcript_render_width(1), 1);
        assert_eq!(transcript_render_width(80), 79);
    }

    #[test]
    fn live_thinking_indicator_reserves_terminal_wrap_guard() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.apply_thinking_delta("x".repeat(80));

        let text = transcript_live_indicator_text(&state, transcript_render_width(80))
            .expect("live indicator");
        let lines = flatten_lines(&text);

        assert!(lines[0].contains("Thinking"), "live status: {lines:?}");
        assert!(
            !lines[0].contains("  thinking"),
            "live thinking status should be capitalized: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 79),
            "live indicator should reserve the terminal auto-wrap guard: {lines:?}"
        );
        let style = span_style_for(&text, "xxx").expect("streaming thinking detail");
        assert_eq!(style.bg, Some(thinking_bg()));
        assert!(
            lines[1].starts_with("• "),
            "live thinking detail: {lines:?}"
        );
        assert!(!lines[1].contains('│'), "live thinking detail: {lines:?}");
    }

    #[test]
    fn cached_thinking_render_reserves_terminal_wrap_guard() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let item = thinking_line("**Addressing user frustration** ".repeat(8));
        let (text, _) = cached_transcript_render(&mut state, &item, 32);
        let lines = flatten_lines(&text);
        assert!(
            lines
                .iter()
                .all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 31),
            "thinking render must leave a guard column for terminal auto-wrap: {lines:?}"
        );
        assert!(
            lines.first().is_some_and(|line| line.starts_with("• ")),
            "thinking should start with a bullet: {lines:?}"
        );
        assert!(
            lines.iter().skip(1).all(|line| line.starts_with("  ")),
            "wrapped thinking should align under the bullet text: {lines:?}"
        );
    }

    #[test]
    fn thinking_history_has_muted_background_without_header_spacer() {
        let text = line_to_text(&thinking_line("checking the next step".to_string()), 80);
        let body_style = span_style_for(&text, "checking").expect("thinking body");
        let lines = flatten_lines(&text);

        assert_eq!(body_style.bg, Some(thinking_bg()));
        assert_eq!(body_style.fg, Some(tui_theme().thinking_fg));
        assert_eq!(
            lines.first().map(String::as_str),
            Some("• checking the next step")
        );
        assert!(
            lines.iter().all(|line| !line.contains('▸')),
            "thinking marker should be hidden without adding a spacer row: {lines:?}"
        );
        assert!(
            lines.iter().all(|line| !line.contains("thinking (")),
            "thinking word-count title should stay hidden without adding a spacer row: {lines:?}"
        );
    }

    #[test]
    fn steering_history_has_distinct_highlight_and_gutter() {
        let text = line_to_text(
            &Line_::Steering("wolf = dext my bad. old names.".to_string()),
            80,
        );
        let lines = flatten_lines(&text);
        let body_style = span_style_for(&text, "wolf = dext").expect("steering body");
        let gutter_style = span_style_for(&text, "┃").expect("steering gutter");

        assert_eq!(
            lines.first().map(String::as_str),
            Some("┃ wolf = dext my bad. old names.")
        );
        assert!(lines.iter().all(|line| !line.contains(">>")));
        assert_eq!(body_style.bg, Some(steering_bg()));
        assert_eq!(gutter_style.bg, Some(steering_bg()));
        assert_ne!(body_style.bg, Some(thinking_bg()));
        assert_eq!(body_style.fg, Some(tui_theme().steering_fg));
        assert_eq!(gutter_style.fg, Some(tui_theme().steering_gutter));
        assert!(gutter_style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn thinking_body_wraps_on_word_boundaries_with_bullet_alignment() {
        let text = line_to_text(
            &thinking_line("I need to keep working on fixing Clippy. It seems like I should read the SessionHeader struct and check its default nested provenance. I might be able to patch it directly, but I should inspect the imports too.".to_string()),
            74,
        );
        let lines = flatten_lines(&text);

        assert!(
            lines.first().is_some_and(|line| line.starts_with("• ")),
            "thinking body should start with one bullet: {lines:?}"
        );
        assert!(
            lines.iter().skip(1).all(|line| line.starts_with("  ")),
            "continuation rows should align under the bullet text: {lines:?}"
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.starts_with("  ruct") || line.starts_with("  d ")),
            "thinking body should avoid mid-word wrap fragments like the reported UX issue: {lines:?}"
        );
    }

    #[test]
    fn empty_text_completion_discards_live_preview_context_estimate() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.history_chars = 100;
        state.apply_event(AgentEvent::TextDelta("discarded".to_string()));
        assert_eq!(state.history_chars, 109);
        assert_eq!(state.stream_chars, 9);

        state.apply_event(AgentEvent::TextBlockComplete(String::new()));

        assert_eq!(state.history_chars, 100);
        assert_eq!(state.stream_chars, 0);
        assert!(state.streaming_text.is_empty());
        assert!(state.pending_insert.is_empty());
    }

    #[test]
    fn runtime_control_abort_discards_live_preview_context_estimate() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.history_chars = 100;
        state.apply_event(AgentEvent::TextDelta("discarded".to_string()));

        state.apply_event(AgentEvent::RuntimeControlApplied {
            commands: 1,
            model_changed: false,
            effort_changed: true,
            mode_changed: false,
            stream_aborted: true,
        });

        assert_eq!(state.history_chars, 100);
        assert_eq!(state.stream_chars, 0);
        assert!(state.streaming_text.is_empty());
        assert!(state.streaming_thinking.is_empty());
    }

    #[test]
    fn repeated_assistant_prefix_is_dimmed_after_first_response() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        state.apply_event(AgentEvent::TextBlockComplete("first".to_string()));
        state.apply_event(AgentEvent::TextBlockComplete("second".to_string()));

        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::AnswerPart {
                    dim_prefix: false,
                    ..
                },
                Line_::AnswerGap { .. },
                Line_::AnswerPart {
                    dim_prefix: true,
                    ..
                }
            ]
        ));
        let text = line_to_text(state.pending_insert.last().unwrap(), 80);
        let style = span_style_for(&text, "dext").expect("dext label");
        assert_eq!(style.fg, Some(Color::DarkGray));
    }

    #[test]
    fn merge_consecutive_read_file_tracks_line_span_and_coverage() {
        let items = merge_consecutive_tools(vec![
            tool_line(
                "#1.44",
                "read_file",
                "read_file: src/main.rs (offset=6410, limit=2)",
                Some(true),
                "6410\talpha\n6411\tbravo\n",
            ),
            tool_line(
                "#1.45",
                "read_file",
                "read_file: src/main.rs (offset=6412, limit=2)",
                Some(true),
                "6412\tcharlie\n6413\tdelta\n",
            ),
        ]);

        let Line_::Tool {
            summary,
            group_count,
            group_lines,
            ..
        } = &items[0]
        else {
            panic!("expected grouped tool");
        };
        assert_eq!(*group_count, 2);
        assert_eq!(*group_lines, 4);
        assert!(
            summary.contains("src/main.rs (2 reads, 4 lines inspected"),
            "{summary}"
        );
        assert!(summary.contains("lines 6410-6413"), "{summary}");
    }

    #[test]
    fn merge_consecutive_tools_is_idempotent_for_prepared_retry_batches() {
        let mut items = merge_consecutive_tools(vec![
            tool_line(
                "#1.44",
                "read_file",
                "read_file: src/main.rs (offset=6410, limit=2)",
                Some(true),
                "6410\talpha\n6411\tbravo\n",
            ),
            tool_line(
                "#1.45",
                "read_file",
                "read_file: src/main.rs (offset=6412, limit=2)",
                Some(true),
                "6412\tcharlie\n6413\tdelta\n",
            ),
        ]);
        let prepared = items.clone();
        assert!(merge_consecutive_tools(prepared.clone()) == prepared);

        items.push(tool_line(
            "#1.46",
            "read_file",
            "read_file: src/main.rs (offset=6414, limit=2)",
            Some(true),
            "6414\techo\n6415\tfoxtrot\n",
        ));
        let merged = merge_consecutive_tools(items);
        let Line_::Tool {
            group_count,
            group_lines,
            group_chunks,
            ..
        } = &merged[0]
        else {
            panic!("expected grouped tool");
        };
        assert_eq!(*group_count, 3);
        assert_eq!(*group_lines, 6);
        assert_eq!(group_chunks.len(), 3);
    }

    #[test]
    fn density_separator_renders_every_tenth_tool_call() {
        let mut item = tool_line("#1.10", "bash", "bash: true", Some(true), "ok");
        if let Line_::Tool { density_rank, .. } = &mut item {
            *density_rank = 10;
        }
        let lines = flatten_lines(&line_to_text(&item, 100));
        assert!(
            lines
                .first()
                .is_some_and(|line| line.contains("tool call 10")),
            "{lines:?}"
        );
    }

    #[test]
    fn tool_row_dedupes_summary_name_prefix() {
        let item = tool_line(
            "#1.2",
            "read_file",
            "read_file: src/tui.rs (limit=20)",
            Some(true),
            "1\tfn main() {}\n",
        );
        let text = line_to_text(&item, 120);
        let lines = flatten_lines(&text);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("#1.2 read_file: src/tui.rs (limit=20)"))
        );
        assert!(
            !lines
                .iter()
                .any(|line| line.contains("read_file read_file:"))
        );
    }

    #[test]
    fn background_compaction_status_never_claims_a_turn_and_fences_late_apply() {
        let mut state = TuiState::new(
            "test-model".into(),
            model_context_window("test-model"),
            ".".into(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let status = |phase: &str| AgentEvent::BackgroundCompaction {
            version: 1,
            session_id: "session".into(),
            session_epoch: 1,
            job_id: "job".into(),
            origin_turn_id: "turn".into(),
            phase: phase.into(),
            blocking: phase == "waiting",
            reason: "fixture".into(),
            elapsed_ms: 1,
            wait_ms: 0,
            before_chars: 1000,
            after_chars: None,
            usage_known: true,
        };
        state.apply_event(status("running"));
        assert!(!state.agent_busy);
        assert!(!state.compacting);
        assert_eq!(derived_busy_status(&state), "ready · background summary");
        state.apply_event(status("waiting"));
        assert!(!state.agent_busy);
        assert_eq!(derived_busy_status(&state), "waiting for compaction");
        state.apply_event(status("cancelled"));
        state.apply_event(status("ready"));
        assert!(state.background_compaction.is_none());
        let before = state.pending_insert.len();
        state.apply_event(AgentEvent::CompactEnd {
            before: 20,
            after: 4,
            summary: "stale".into(),
            job_id: Some("job".into()),
            background: true,
        });
        assert_eq!(state.pending_insert.len(), before);
        state.apply_event(status("running"));
        state.set_agent_busy(true);
        state.apply_event(AgentEvent::CompactEnd {
            before: 20,
            after: 4,
            summary: "applied".into(),
            job_id: Some("job".into()),
            background: true,
        });
        assert!(state.agent_busy);
        state.apply_event(status("applied"));
        assert!(state.background_compaction.is_none());
    }

    #[test]
    fn compact_end_after_idle_manual_compact_marks_ready() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        state.apply_event(AgentEvent::CompactStart);
        assert!(state.agent_busy);
        assert_eq!(derived_busy_status(&state), "compacting history");

        state.apply_event(AgentEvent::CompactEnd {
            before: 20,
            after: 4,
            summary: "Task\n- reviewed compaction".to_string(),
            job_id: None,
            background: false,
        });

        assert!(!state.agent_busy);
        assert_eq!(state.status, "ready");
        assert!(transcript_live_indicator_text(&state, 80).is_none());
        let summary_queued = state.pending_insert.iter().any(
            |line| matches!(line, Line_::Assistant { text, .. } if text.contains("reviewed compaction")),
        );
        assert!(
            summary_queued,
            "compaction summary must land in TUI history"
        );
    }

    #[test]
    fn compact_end_during_turn_resumes_busy_status() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;

        state.apply_event(AgentEvent::CompactStart);
        state.apply_event(AgentEvent::CompactEnd {
            before: 20,
            after: 4,
            summary: String::new(),
            job_id: None,
            background: false,
        });

        assert!(state.agent_busy);
        assert_eq!(derived_busy_status(&state), "thinking");
    }

    #[test]
    fn generic_slash_event_clears_live_preview_state_and_uses_faded_info() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.status = "scroll: live".to_string();
        state.stream_started_at = Some(Instant::now());
        state.stream_chars = 42;
        state.streaming_text = "stale answer".to_string();
        state.streaming_thinking = "thinking".to_string();
        state.live_tools.push(LiveTool {
            call_id: "call-1".to_string(),
            call_tag: "#1.1".to_string(),
            name: "bash".to_string(),
            summary: "bash: pwd".to_string(),
            running: true,
            started: Some(Instant::now()),
            phase: None,
        });

        state.apply_event(AgentEvent::Slash("ok".to_string()));

        assert!(!state.agent_busy);
        assert_eq!(state.status, "ready");
        assert!(state.streaming_text.is_empty());
        assert!(state.streaming_thinking.is_empty());
        assert!(state.stream_started_at.is_none());
        assert_eq!(state.stream_chars, 0);
        assert!(state.live_tools.is_empty());
        assert!(
            state
                .pending_insert
                .last()
                .is_some_and(|line| matches!(line, Line_::Info(msg) if msg == "ok"))
        );
    }

    #[test]
    fn structured_slash_event_keeps_unadorned_layout_line() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        state.apply_event(AgentEvent::StructuredSlash(
            "Heading\n  /help   show help".to_string(),
        ));

        assert!(state.pending_insert.last().is_some_and(
            |line| matches!(line, Line_::Slash(msg) if msg == "Heading\n  /help   show help")
        ));
    }

    #[test]
    fn user_cards_render_markdown() {
        let text = line_to_text(&Line_::User("# Heading\n- item".to_string()), 120);
        let lines = flatten_lines(&text);
        assert!(lines.iter().any(|line| line.contains("you")));
        let heading_style = span_style_for(&text, "Heading").expect("heading span");
        assert_eq!(heading_style.fg, Some(Color::LightCyan));
        assert!(matches!(heading_style.bg, None | Some(Color::Reset)));
        assert!(heading_style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn set_last_tool_expanded_toggles_matching_tool_in_place() {
        let mut items = vec![tool_line(
            "#1.1",
            "bash",
            "bash: cargo test",
            Some(true),
            "ok",
        )];

        assert!(set_last_tool_expanded(&mut items, "bash", true));
        assert!(matches!(
            items.as_slice(),
            [Line_::Tool { expanded: true, .. }]
        ));
    }

    #[test]
    fn collapse_marks_transcript_for_rebuild() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let mut item = tool_line(
            "#1.1",
            "bash",
            "bash: cargo test",
            Some(true),
            "line 1\nline 2\nline 3\nline 4\nline 5\n",
        );
        if let Line_::Tool { expanded, .. } = &mut item {
            *expanded = true;
        }
        state.transcript.push(item);

        state.last_expandable = Some(ExpandableBlock {
            name: "bash".to_string(),
            expanded: true,
        });

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(state.transcript_needs_rebuild);
        assert!(matches!(
            state.transcript.as_slice(),
            [Line_::Tool {
                expanded: false,
                ..
            }]
        ));
        assert!(
            state
                .last_expandable
                .as_ref()
                .is_some_and(|block| !block.expanded)
        );
        assert_eq!(state.status, "collapsed");
    }

    #[test]
    fn diff_preview_prioritizes_changed_lines_over_diff_boilerplate() {
        let mut lines = Vec::new();
        let diff = "diff --git a/src/tui.rs b/src/tui.rs\nindex 123..456 100644\n--- a/src/tui.rs\n+++ b/src/tui.rs\n@@ -1,3 +1,4 @@ fn demo()\n-old\n+new\n context\n";

        let remaining = push_diff_preview(&mut lines, diff, 8, 120);
        let rendered: Vec<String> = lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect()
            })
            .collect();

        assert_eq!(remaining, 0);
        assert_eq!(rendered.len(), 3);
        assert!(rendered[0].contains("@@ -1,3 +1,4 @@ fn demo()"));
        assert!(rendered[1].contains("-old"));
        assert!(rendered[2].contains("+new"));
        assert!(!rendered.iter().any(|line| line.contains("diff --git")));
        assert!(
            !rendered
                .iter()
                .any(|line| line.contains("+++ b/src/tui.rs"))
        );
    }

    #[test]
    fn edit_tool_renders_path_chip_and_diff_preview() {
        let item = tool_line(
            "#1.2",
            "edit_file",
            "edit_file: src/tui.rs (+2 −1)",
            Some(true),
            "--- a/src/tui.rs\n+++ b/src/tui.rs\n@@ -10,2 +10,3 @@ fn demo()\n-old\n+new\n+more\n",
        );
        let text = line_to_text(&item, 120);
        let lines = flatten_lines(&text);

        assert!(lines.iter().any(|line| line.contains("↳ tui.rs")));
        assert!(
            lines
                .iter()
                .any(|line| line.contains("@@ -10,2 +10,3 @@ fn demo()"))
        );
        assert!(lines.iter().any(|line| line.contains("-old")));
        assert!(lines.iter().any(|line| line.contains("+new")));
        assert!(!lines.iter().any(|line| line.contains("+++ b/src/tui.rs")));
    }

    #[test]
    fn write_tool_renders_path_chip_and_colored_diff_preview() {
        let item = tool_line(
            "#1.3w",
            "write_file",
            "write_file: src/new.rs (32 bytes)",
            Some(true),
            "@@ -0,0 +1,2 @@\n+fn main() {}\n+// done\n",
        );
        let text = line_to_text(&item, 120);
        let lines = flatten_lines(&text);

        assert!(lines.iter().any(|line| line.contains("↳ new.rs")));
        assert!(lines.iter().any(|line| line.contains("+fn main() {}")));
        let added_style = span_style_for(&text, "+fn main() {}").expect("added line span");
        assert_eq!(added_style.fg, Some(Color::Green));
    }

    #[test]
    fn failed_long_tool_output_remains_expandable_after_flush_sync() {
        let item = tool_line(
            "#1.4f",
            "multi_edit",
            "multi_edit: src/tui.rs",
            Some(false),
            "line 1\nline 2\nline 3\nline 4\nline 5\nline 6\n",
        );
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        sync_last_expandable(&mut state, std::slice::from_ref(&item));
        assert!(
            state
                .last_expandable
                .as_ref()
                .is_some_and(|block| block.name == "multi_edit" && !block.expanded)
        );
        let lines = flatten_lines(&line_to_text(&item, 120));
        assert!(
            lines.iter().any(|line| line.contains("Ctrl+O")),
            "{lines:?}"
        );
    }

    #[test]
    fn failed_edit_tool_explicitly_reports_atomic_noop() {
        let item = tool_line(
            "#1.4e",
            "multi_edit",
            "multi_edit: src/tui.rs",
            Some(false),
            "edit[1]: old_string not found",
        );
        let text = line_to_text(&item, 120);
        let lines = flatten_lines(&text);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("edit[1]: old_string not found")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("no edits applied")),
            "{lines:?}"
        );
        let style = span_style_for(&text, "no edits applied").expect("atomicity style");
        assert_eq!(style.fg, Some(Color::Green));
        assert!(style.add_modifier.contains(Modifier::BOLD));

        let mut expanded = item;
        if let Line_::Tool { expanded, .. } = &mut expanded {
            *expanded = true;
        }
        let expanded_lines = flatten_lines(&line_to_text(&expanded, 120));
        assert!(
            expanded_lines
                .iter()
                .any(|line| line.contains("no edits applied")),
            "{expanded_lines:?}"
        );
    }

    #[test]
    fn expanded_tool_renders_full_output_inline_without_secondary_block() {
        let mut item = tool_line(
            "#1.3",
            "bash",
            "bash: printf lines",
            Some(true),
            "line 1\nline 2\nline 3\nline 4\nline 5\n",
        );
        if let Line_::Tool { expanded, .. } = &mut item {
            *expanded = true;
        }
        let text = line_to_text(&item, 120);
        let lines = flatten_lines(&text);

        assert!(
            lines.iter().any(|line| line.contains("line 5")),
            "{lines:?}"
        );
        assert!(
            lines.iter().any(|line| line.contains("Ctrl+O collapse")),
            "{lines:?}"
        );
        assert!(
            !lines.iter().any(|line| line.contains("bash (expanded)")),
            "{lines:?}"
        );
    }

    #[test]
    fn expanded_markdownish_tool_renders_markdown() {
        let mut item = tool_line("#1.4", "rg", "rg: markdown", Some(true), "# Plan\n- step");
        if let Line_::Tool { expanded, .. } = &mut item {
            *expanded = true;
        }
        let text = line_to_text(&item, 120);
        let heading_style = span_style_for(&text, "Plan").expect("plan span");
        assert_eq!(heading_style.fg, Some(Color::LightCyan));
        assert!(matches!(heading_style.bg, None | Some(Color::Reset)));
        assert!(heading_style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn prefixed_expanded_tool_lines_wrap_inside_available_width() {
        let repeated = "long token ".repeat(32);
        let mut item = tool_line("#1.5", "rg", "rg: long token", Some(true), &repeated);
        if let Line_::Tool { expanded, .. } = &mut item {
            *expanded = true;
        }
        let text = line_to_text(&item, 40);
        let lines = flatten_lines(&text);
        let body = lines
            .iter()
            .filter(|line| line.starts_with("│ "))
            .collect::<Vec<_>>();
        assert!(body.len() > 1, "body lines: {body:?}");
        assert!(
            body.iter()
                .all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 40),
            "body lines: {body:?}"
        );
    }

    #[test]
    fn tool_header_wraps_long_rg_summary_inside_available_width() {
        let item = tool_line(
            "#2.71",
            "rg",
            "rg: /build_streaming_request|history_to_oai_messages|anthropic|tool_result|is_error|provider_tool_result|chatgpt_input_serializes_function_call_without_id_field/ in src/main_tests.rs (+1 args)",
            Some(true),
            "src/main_tests.rs:1:match\n",
        );
        let text = line_to_text(&item, 74);
        let lines = flatten_lines(&text);

        assert!(
            lines.len() > 1,
            "long rg header should wrap instead of relying on terminal overflow: {lines:?}"
        );
        assert!(
            lines[0].starts_with("✓ #2.71 rg"),
            "first header line should keep the check mark/tag/tool: {lines:?}"
        );
        assert!(
            lines.iter().skip(1).any(|line| line.starts_with("  ")),
            "wrapped rg arguments should continue inside the content lane: {lines:?}"
        );
        assert!(
            lines
                .iter()
                .all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 74),
            "rg header lines must not exceed transcript width: {lines:?}"
        );
    }

    #[test]
    fn narrow_tool_header_still_stays_inside_width() {
        let item = tool_line(
            "#123.456",
            "read_symbol",
            "read_symbol: extraordinarily_long_symbol_name_that_needs_wrapping @ src/really/deep/path/file.rs",
            Some(true),
            "ok\n",
        );
        let lines = flatten_lines(&line_to_text(&item, 12));
        assert!(
            lines
                .iter()
                .all(|line| unicode_width::UnicodeWidthStr::width(line.as_str()) <= 12),
            "narrow tool header lines must stay inside transcript width: {lines:?}"
        );
    }

    #[test]
    fn non_markdown_expanded_tool_stays_raw() {
        let mut item = tool_line(
            "#1.6",
            "bash",
            "bash: echo hello",
            Some(true),
            "echo hello\ncargo test",
        );
        if let Line_::Tool { expanded, .. } = &mut item {
            *expanded = true;
        }
        let text = line_to_text(&item, 120);
        let lines = flatten_lines(&text);
        assert!(lines.iter().any(|line| line.contains("echo hello")));
        assert!(lines.iter().any(|line| line.contains("cargo test")));
        let raw_style = span_style_for(&text, "echo hello").expect("raw span");
        assert_eq!(raw_style.fg, Some(Color::DarkGray));
        assert_eq!(raw_style.bg, None);
    }

    #[test]
    fn markdownish_detection_handles_line_numbered_markdown() {
        let content = strip_content_line_numbers("1\t# Heading\n2\t- item\n");
        assert!(looks_like_markdownish_tool_content("read_file", &content));
    }

    #[test]
    fn transcript_render_cache_bounds_width_variants() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let item = Line_::Assistant {
            text: "# Heading\n- item".to_string(),
            dim_prefix: false,
        };

        for width in [40, 80, 120] {
            let (_, height) = cached_transcript_render(&mut state, &item, width);
            assert!(height >= 1);
        }

        let key = line_cache_key(&item);
        let entry = state.render_cache.get(&key).expect("cache entry");
        assert_eq!(entry.renders.len(), 1);
        let cached = entry
            .renders
            .get(&transcript_render_width(120))
            .expect("latest width variant");
        assert!(cached.height >= 1);
        assert!(cached.weight > 0);
        assert_eq!(cached.weight, text_render_weight(&cached.text));
        assert_eq!(state.render_cache_weight, cached.weight);
    }

    #[test]
    fn render_cache_weight_stays_consistent_when_width_variants_are_evicted() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let item = Line_::Assistant {
            text: "cache weight invariant ".repeat(16),
            dim_prefix: false,
        };

        for width in 20..80 {
            cached_transcript_render(&mut state, &item, width);
            let summed = state
                .render_cache
                .values()
                .flat_map(|entry| entry.renders.values())
                .fold(0usize, |weight, cached| {
                    weight.saturating_add(cached.weight)
                });
            assert_eq!(state.render_cache_weight, summed);
            assert!(state.render_cache_weight <= RENDER_CACHE_MAX_BYTES);
        }
    }

    #[test]
    fn usage_update_sets_session_usage_without_turn_end_double_counting() {
        let mut state = TuiState::new(
            "gpt-5.4".to_string(),
            model_context_window("gpt-5.4"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let turn = Usage {
            input: 120_000,
            output: 5_400,
            cache_create: 0,
            cache_read: 40_000,
            cost_usd: None,
            unpriced_cost_usd: 0.0,
        };
        let session = Usage {
            input: 828_300,
            output: 5_400,
            cache_create: 0,
            cache_read: 40_000,
            cost_usd: None,
            unpriced_cost_usd: 0.0,
        };

        state.apply_event(AgentEvent::UsageUpdate { turn, session });
        state.apply_event(AgentEvent::TurnEnd {
            usage: turn,
            failed: false,
        });

        assert_eq!(state.usage.input, 828_300);
        assert_eq!(state.usage.output, 5_400);
        assert_eq!(state.usage.cache_read, 40_000);
        assert_eq!(state.usage.actual_input_tokens(), 828_300);
        assert_eq!(state.usage.cached_input_tokens(), 40_000);
        assert_eq!(state.last_turn_context_tokens, 165_400);
    }

    #[test]
    fn ctx_meter_tracks_last_request_not_sum_of_iterations() {
        // Regression: the emitter used to pass the accumulated per-turn
        // usage, so a 15-iteration tool-calling turn reported 15× the real
        // context. The TUI must reflect only the most recent request.
        let mut state = TuiState::new(
            "gpt-5.4".to_string(),
            model_context_window("gpt-5.4"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let mut session = Usage::default();
        let per_iter = Usage {
            input: 6_000,
            output: 400,
            cache_create: 0,
            cache_read: 60_000,
            cost_usd: None,
            unpriced_cost_usd: 0.0,
        };
        for _ in 0..10 {
            session.add(per_iter);
            state.apply_event(AgentEvent::UsageUpdate {
                turn: per_iter,
                session,
            });
        }
        assert_eq!(state.last_turn_context_tokens, 66_400);
        assert_eq!(state.usage.input, 60_000);
        assert_eq!(state.usage.cache_read, 600_000);
    }

    #[test]
    fn status_splits_actual_and_cached_input() {
        let mut state = TuiState::new(
            "gpt-5.4".to_string(),
            model_context_window("gpt-5.4"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.usage = Usage {
            input: 47_000,
            output: 5_300,
            cache_create: 0,
            cache_read: 268_000,
            cost_usd: None,
            unpriced_cost_usd: 0.0,
        };
        let line = status_detail_spans(&state)
            .into_iter()
            .map(|span| span.content.into_owned())
            .collect::<String>();
        assert!(line.contains("input 315.0k"), "{line}");
        assert!(line.contains("new 47.0k"), "{line}");
        assert!(line.contains("cache r 268.0k w 0"), "{line}");
        assert!(line.contains("out 5.3k"), "{line}");

        state.usage = Usage {
            input: 47_000,
            output: 5_300,
            cache_create: 0,
            cache_read: 0,
            cost_usd: None,
            unpriced_cost_usd: 0.0,
        };
        let line = status_detail_spans(&state)
            .into_iter()
            .map(|span| span.content.into_owned())
            .collect::<String>();
        assert!(line.contains("input 47.0k"), "{line}");
        assert!(!line.contains("cache r"), "{line}");
        assert!(line.contains("out 5.3k"), "{line}");
    }

    #[test]
    fn ctx_meter_sums_anthropic_cache_create_read_and_output() {
        // Native usage totals include output tokens; context pressure includes
        // input, output, cache reads, and cache writes.
        let mut state = TuiState::new(
            "claude-opus-4-6".to_string(),
            model_context_window("claude-opus-4-6"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let turn = Usage {
            input: 8_000,
            output: 500,
            cache_create: 12_000,
            cache_read: 40_000,
            cost_usd: None,
            unpriced_cost_usd: 0.0,
        };
        state.apply_event(AgentEvent::UsageUpdate {
            turn,
            session: turn,
        });
        assert_eq!(state.last_turn_context_tokens, 60_500);
    }

    #[test]
    fn context_meter_uses_chatgpt_catalog_window() {
        let _guard = env_lock();
        let root = std::env::temp_dir().join(format!(
            "dext-tui-ctx-window-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock drift")
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("create temp dir");
        unsafe {
            std::env::set_var("DEXT_HOME", &root);
            std::env::remove_var("DEXT_CONTEXT_WINDOW");
            std::env::remove_var("DEXT_CONTEXT_WINDOW_TOKENS");
        }

        let mut state = TuiState::new(
            "gpt-6.2-astra".to_string(),
            model_context_window("gpt-6.2-astra"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.last_turn_context_tokens = 160_000;

        let rendered = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();

        unsafe {
            std::env::remove_var("DEXT_HOME");
            std::env::remove_var("DEXT_CONTEXT_WINDOW");
            std::env::remove_var("DEXT_CONTEXT_WINDOW_TOKENS");
        }
        let _ = std::fs::remove_dir_all(&root);

        assert!(rendered.contains("Ctx ["), "{rendered}");
        assert!(rendered.contains("59%"), "{rendered}");
        let details = status_detail_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();
        assert!(details.contains("160.0k/272.0k"), "{details}");
    }

    #[test]
    fn status_detail_spans_render_external_telemetry_counters() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.external_telemetry = ExternalTelemetry {
            dedupe_hits: 2,
            similarity_blocks: 1,
            circuit_breaker_trips: 3,
            partial_delivery_hints: 1,
            http_retries: 4,
            empty_tool_call_hints: 6,
        };
        let rendered = status_detail_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();
        assert!(
            rendered.contains("ext d2 cb3 sg1 ph1 rt4 et6"),
            "{rendered}"
        );
    }

    #[test]
    fn status_detail_spans_render_only_nonzero_external_telemetry_counters() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.external_telemetry = ExternalTelemetry {
            dedupe_hits: 0,
            similarity_blocks: 5,
            circuit_breaker_trips: 0,
            partial_delivery_hints: 0,
            http_retries: 0,
            empty_tool_call_hints: 0,
        };
        let rendered = status_detail_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();
        assert!(rendered.contains("ext sg5"), "{rendered}");
        assert!(!rendered.contains("d0"), "{rendered}");
        assert!(!rendered.contains("cb0"), "{rendered}");
        assert!(!rendered.contains("ph0"), "{rendered}");
        assert!(!rendered.contains("rt0"), "{rendered}");
        assert!(!rendered.contains("et0"), "{rendered}");
    }

    #[test]
    fn provider_and_model_arg_completions_use_canonical_choices() {
        let _guard = env_lock();
        let root = std::env::temp_dir().join(format!(
            "dext-tui-provider-model-completions-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock drift")
                .as_nanos()
        ));
        std::fs::create_dir_all(&root).expect("create temp dir");
        let old_dext_home = std::env::var_os("DEXT_HOME");
        unsafe {
            std::env::set_var("DEXT_HOME", &root);
        }

        let result = (|| -> Result<()> {
            let mut store = load_auth_store()?;
            store.providers.insert(
                "glm".to_string(),
                StoredCredential::ApiKey {
                    key: "glm-test-key".to_string(),
                },
            );
            store.providers.insert(
                "chatgpt".to_string(),
                StoredCredential::ApiKey {
                    key: "eyJhbGciOiJIUzI1NiJ9.eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF9hY2NvdW50X2lkIjoiYWNjdF90ZXN0In19.signature".to_string(),
                },
            );
            crate::save_auth_store(&store)?;

            let login_texts = slash_completions("/login ")
                .into_iter()
                .map(|completion| completion.text)
                .collect::<Vec<_>>();
            let expected_login_texts = load_provider_catalog()?
                .providers
                .into_iter()
                .map(|profile| format!("/login {}", profile.id))
                .collect::<Vec<_>>();
            assert_eq!(login_texts, expected_login_texts);

            let completions = model_arg_completions("");
            let texts: Vec<String> = completions.into_iter().map(|c| c.text).collect();
            assert!(
                texts.iter().any(|t| t == "/model chatgpt/gpt-6.2-astra"),
                "{texts:?}"
            );
            assert!(
                texts.iter().any(|t| t == "/model chatgpt/gpt-6.2-sol"),
                "{texts:?}"
            );
            assert!(texts.iter().any(|t| t == "/model glm-5.1"), "{texts:?}");
            Ok(())
        })();

        unsafe {
            if let Some(value) = old_dext_home {
                std::env::set_var("DEXT_HOME", value);
            } else {
                std::env::remove_var("DEXT_HOME");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
        result.expect("provider and model completions should use canonical choices");
    }

    #[test]
    fn status_spans_render_updated_provider_and_model() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::TurnDiagnostics {
            provider: "chatgpt".to_string(),
            api_family: "chatgpt-responses".to_string(),
            auth_source: "auth:chatgpt".to_string(),
            model: "gpt-4o".to_string(),
            context_window: Some(128_000),
            last_retry_reason: None,
            workaround_fired: false,
            turn_duration_ms: None,
            context_mode: None,
            tool_profile: None,
            compacted: None,
        });
        let rendered = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();
        assert!(rendered.contains(" │ GPT-4o "), "{rendered}");
        assert!(!rendered.contains("chatgpt/"), "{rendered}");
        assert!(!rendered.contains("chatgpt:chatgpt"), "{rendered}");
        assert!(!rendered.contains("chatgpt-responses"), "{rendered}");
        assert!(rendered.contains("GPT-4o"), "{rendered}");
    }

    #[test]
    fn status_spans_do_not_render_context_mode_label() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.context_mode = ContextMode::Frugal;

        let rendered = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();

        assert!(!rendered.contains("frugal"), "{rendered}");
    }

    #[test]
    fn turn_diagnostics_updates_context_mode_without_status_label() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        state.apply_event(AgentEvent::TurnDiagnostics {
            provider: "test".to_string(),
            api_family: "test".to_string(),
            auth_source: "test".to_string(),
            model: "test-model".to_string(),
            context_window: None,
            last_retry_reason: None,
            workaround_fired: false,
            turn_duration_ms: None,
            context_mode: Some(ContextMode::Frugal),
            tool_profile: None,
            compacted: None,
        });

        assert_eq!(state.context_mode, ContextMode::Frugal);
        let rendered = status_spans(&state)
            .into_iter()
            .map(|span| span.content)
            .collect::<String>();
        assert!(!rendered.contains("frugal"), "{rendered}");
    }

    #[test]
    fn derived_busy_status_prefers_live_tool_graph() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.status = "thinking".to_string();
        state.live_tools.push(LiveTool {
            call_id: "call-1".to_string(),
            call_tag: "#1.1".to_string(),
            name: "bash".to_string(),
            summary: "bash: curl".to_string(),
            running: true,
            started: None,
            phase: None,
        });
        assert_eq!(derived_busy_status(&state), "running bash");
    }

    #[test]
    fn derived_busy_status_shows_retry_when_no_active_tools() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.apply_event(AgentEvent::HttpRetry {
            attempt: 5,
            wait_secs: 8,
            reason: "transient HTTP 503".into(),
        });
        assert_eq!(derived_busy_status(&state), "retry backoff 5");
        assert!(
            state
                .debug_events
                .iter()
                .any(|event| event.contains("attempt 5 · wait 8s"))
        );
        assert!(!state.debug_events.iter().any(|event| event.contains("5/4")));
    }

    #[test]
    fn abstract_input_for_display_short_input_unchanged() {
        let input = "hello\nworld\nfoo";
        assert_eq!(abstract_input_for_display(input), None);
    }

    #[test]
    fn abstract_input_for_display_single_long_paragraph_is_collapsed() {
        let long: String = (0..60).map(|i| format!("w{i}\n")).collect();
        let long = long.trim_end();
        let result = abstract_input_for_display(long).expect("collapsed paste preview");
        assert!(result.contains("[paste #1 +60 words hidden]"));
        assert!(!result.contains("full content preserved"));
        assert!(!result.contains("w30"));
    }

    #[test]
    fn abstract_input_for_display_preserves_short_paragraphs() {
        let first: String = (0..3).map(|i| format!("instruction {i}\n")).collect();
        let second: String = (0..60).map(|i| format!("paste_line_{i}\n")).collect();
        let input = format!("{}\n\n{}", first.trim_end(), second.trim_end());
        let result = abstract_input_for_display(&input).expect("collapsed second paragraph");
        assert!(result.contains("instruction 0"));
        assert!(result.contains("instruction 2"));
        assert!(result.contains("[paste #1 +60 words hidden]"));
        assert!(!result.contains("paste_line_30"));
    }

    #[test]
    fn abstract_input_for_display_numbers_multiple_large_pastes() {
        let first = "do stuff";
        let second: String = (0..55).map(|i| format!("p1_{i}\n")).collect();
        let third = "middle text";
        let fourth: String = (0..80).map(|i| format!("p2_{i}\n")).collect();
        let input = format!(
            "{}\n\n{}\n\n{}\n\n{}",
            first,
            second.trim_end(),
            third,
            fourth.trim_end()
        );
        let result = abstract_input_for_display(&input).expect("multiple collapsed pastes");
        assert!(result.contains("[paste #1 +55 words hidden]"));
        assert!(result.contains("[paste #2 +80 words hidden]"));
        assert!(result.contains("do stuff"));
        assert!(result.contains("middle text"));
    }

    #[test]
    fn paste_preview_survives_typing_after_collapsed_paste() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let paste = (0..60).map(|i| format!("word{i}\n")).collect::<String>();
        handle_paste(&mut state, paste.clone());
        let initial_preview = state.input_display_override.clone().expect("paste preview");
        assert!(initial_preview.contains("[paste #1 +60 words hidden]"));
        assert!(!initial_preview.contains("full content preserved"));
        assert_eq!(state.status, "large paste collapsed in editor");
        assert!(!initial_preview.contains("word30"));

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));
        for c in " done".chars() {
            let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::empty()),
                &tx,
                &runtime_control_tx,
                &steering_tx,
                &interrupt,
            );
        }

        let preview = state.input_display_override.expect("preview after typing");
        assert!(preview.contains("[paste #1 +60 words hidden]"), "{preview}");
        assert!(preview.ends_with(" done"), "{preview}");
        assert!(!preview.contains("word30"), "{preview}");
        assert_eq!(state.input, format!("{} done", paste));
    }

    #[test]
    fn shift_or_alt_enter_inserts_newline_without_submit() {
        for modifiers in [KeyModifiers::SHIFT, KeyModifiers::ALT] {
            let mut state = TuiState::new(
                "test-model".to_string(),
                model_context_window("test-model"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            state.replace_input("hello".to_string());

            let (submit_tx, mut submit_rx) = tokio::sync::mpsc::unbounded_channel();
            let (steering_tx, mut steering_rx) = tokio::sync::mpsc::unbounded_channel();
            let interrupt = Arc::new(AtomicBool::new(false));
            let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Enter, modifiers),
                &submit_tx,
                &runtime_control_tx,
                &steering_tx,
                &interrupt,
            );

            assert_eq!(state.input, "hello\n");
            assert!(submit_rx.try_recv().is_err());
            assert!(steering_rx.try_recv().is_err());
        }
    }

    #[test]
    #[cfg(unix)]
    fn keyboard_enhancement_requires_recognized_direct_terminal() {
        assert!(!terminal_identity_supports_keyboard_enhancement(
            "xterm-256color",
            "Apple_Terminal",
            false
        ));
        assert!(terminal_identity_supports_keyboard_enhancement(
            "xterm-kitty",
            "",
            false
        ));
        assert!(terminal_identity_supports_keyboard_enhancement(
            "xterm-256color",
            "WezTerm",
            false
        ));
        assert!(!terminal_identity_supports_keyboard_enhancement(
            "xterm-256color",
            "WezTerm",
            true
        ));
        assert!(!terminal_identity_supports_keyboard_enhancement(
            "tmux-256color",
            "kitty",
            false
        ));
        assert!(!terminal_identity_supports_keyboard_enhancement(
            "xterm-256color",
            "not-kitty",
            false
        ));
    }

    #[test]
    #[cfg(not(unix))]
    fn keyboard_enhancement_is_off_for_non_unix() {
        assert!(!terminal_supports_keyboard_enhancement());
    }

    #[test]
    fn slash_completion_exposes_reasoning_controls_and_all_effort_levels() {
        let command_texts = slash_completions("/reason")
            .into_iter()
            .map(|completion| completion.text)
            .collect::<Vec<_>>();
        assert_eq!(command_texts, ["/reasoning-mode"]);

        let mode_texts = slash_completions("/reasoning-mode ")
            .into_iter()
            .map(|completion| completion.text)
            .collect::<Vec<_>>();
        assert!(mode_texts.contains(&"/reasoning-mode pro".to_string()));
        assert!(mode_texts.contains(&"/reasoning-mode status".to_string()));

        let effort_texts = slash_completions("/effort min")
            .into_iter()
            .map(|completion| completion.text)
            .collect::<Vec<_>>();
        assert_eq!(effort_texts, ["/effort minimal"]);
    }

    #[test]
    fn slash_completion_catalog_covers_canonical_handled_commands() {
        for command in [
            "/privacy",
            "/preview",
            "/context",
            "/tool-profile",
            "/diagnostics",
            "/shelves",
            "/project-extensions",
            "/undo",
        ] {
            assert!(
                SLASH_COMMANDS
                    .iter()
                    .any(|candidate| candidate.name == command),
                "missing completion for {command}"
            );
        }
        for command in SLASH_COMMANDS {
            assert!(
                crate::is_slash_command(command.name),
                "completion has no slash handler: {}",
                command.name
            );
        }
    }

    #[test]
    fn slash_completion_arrows_select_without_replacing_input_or_history() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "/".to_string();
        state.cursor = state.input.len();
        state.history.push_back("previous prompt".to_string());

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Down, KeyModifiers::empty()),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert_eq!(state.input, "/");
        assert_eq!(state.cursor, 1);
        assert_eq!(state.history_idx, None);
        assert_eq!(state.slash_acomp_sel, Some(1));
        assert!(rx.try_recv().is_err());

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Up, KeyModifiers::empty()),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );
        assert_eq!(state.slash_acomp_sel, Some(0));
    }

    #[test]
    fn ctrl_d_quits_and_emits_quit_command() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (submit_tx, mut submit_rx) = tokio::sync::mpsc::unbounded_channel();
        let (runtime_control_tx, mut runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, mut steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &submit_tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(state.quit);
        assert!(matches!(submit_rx.try_recv(), Ok(FromTui::Quit)));
        assert!(submit_rx.try_recv().is_err());
        assert!(runtime_control_rx.try_recv().is_err());
        assert!(steering_rx.try_recv().is_err());
    }

    #[test]
    fn submitted_quit_command_sets_quit_and_forwards_submit() {
        for command in ["/quit", "/exit"] {
            let mut state = TuiState::new(
                "test-model".to_string(),
                model_context_window("test-model"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            let (submit_tx, mut submit_rx) = tokio::sync::mpsc::unbounded_channel();
            let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
            let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
            let interrupt = Arc::new(AtomicBool::new(false));

            state.input = command.to_string();
            state.cursor = state.input.len();
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
                &submit_tx,
                &runtime_control_tx,
                &steering_tx,
                &interrupt,
            );

            assert!(
                state.quit,
                "submitted {command} must stop the TUI render loop"
            );
            assert!(matches!(
                submit_rx.try_recv(),
                Ok(FromTui::Submit { text, .. }) if text == command
            ));
        }
    }

    #[test]
    fn busy_enter_routes_runtime_controls_separately_from_steering() {
        let cases = [
            (
                "please adjust the current fix",
                false,
                vec!["please adjust the current fix"],
            ),
            (
                "/model chatgpt/gpt-5.3-codex",
                true,
                vec!["/model chatgpt/gpt-5.3-codex"],
            ),
            ("/effort high", true, vec!["/effort high"]),
            (
                "/model chatgpt/gpt-5.3-codex, /effort xhigh",
                true,
                vec!["/model chatgpt/gpt-5.3-codex", "/effort xhigh"],
            ),
            ("/compact status", false, Vec::new()),
        ];
        for (input, runtime_control, expected_messages) in cases {
            let mut state = TuiState::new(
                "glm-5.1".to_string(),
                model_context_window("glm-5.1"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            state.agent_busy = true;
            state.input = input.to_string();
            state.cursor = state.input.len();

            let (submit_tx, mut submit_rx) = tokio::sync::mpsc::unbounded_channel();
            let (runtime_control_tx, mut runtime_control_rx) =
                tokio::sync::mpsc::unbounded_channel();
            let (steering_tx, mut steering_rx) = tokio::sync::mpsc::unbounded_channel();
            let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
                &submit_tx,
                &runtime_control_tx,
                &steering_tx,
                &interrupt,
            );

            if runtime_control {
                for expected in expected_messages {
                    assert_eq!(
                        runtime_control_rx.try_recv().ok().as_deref(),
                        Some(expected)
                    );
                }
                assert!(runtime_control_rx.try_recv().is_err());
                assert!(steering_rx.try_recv().is_err());
                assert_eq!(state.status, "runtime control queued");
                assert!(state.pending_insert.is_empty());
            } else if expected_messages.is_empty() {
                assert!(steering_rx.try_recv().is_err());
                assert!(runtime_control_rx.try_recv().is_err());
                assert_eq!(state.status, "slash command waits until idle");
                assert!(matches!(
                    state.pending_insert.as_slice(),
                    [Line_::Warn(s)] if s.contains("not run while agent is busy")
                ));
            } else {
                assert_eq!(
                    steering_rx.try_recv().ok().as_deref(),
                    expected_messages.first().copied()
                );
                assert!(runtime_control_rx.try_recv().is_err());
                assert_eq!(state.status, "queued for next safe boundary");
                assert!(matches!(
                    state.pending_insert.as_slice(),
                    [Line_::Steering(s), Line_::Blank] if s == input
                ));
            }
            assert!(submit_rx.try_recv().is_err());
            assert!(state.input.is_empty());
        }
    }

    #[test]
    fn login_commands_and_pending_callbacks_stay_masked_and_use_local_channel() {
        let cases = [
            (
                None,
                "/login glm generic-provider-secret-123456",
                "/login glm generic-provider-secret-123456",
            ),
            (
                None,
                "/login chatgpt eyJhbGciOiJIUzI1NiJ9.private.signature",
                "/login chatgpt eyJhbGciOiJIUzI1NiJ9.private.signature",
            ),
            (
                Some("chatgpt"),
                "http://localhost:1455/auth/callback?code=ac_private_code_123456&state=oauth-state",
                "http://localhost:1455/auth/callback?code=ac_private_code_123456&state=oauth-state",
            ),
            (
                Some("chatgpt"),
                "ac_private_code_123456",
                "ac_private_code_123456",
            ),
            (
                Some("chatgpt"),
                "eyJhbGciOiJIUzI1NiJ9.private.signature",
                "eyJhbGciOiJIUzI1NiJ9.private.signature",
            ),
            (
                Some("chatgpt"),
                r#"{"accessToken":"eyJhbGciOiJIUzI1NiJ9.private.signature"}"#,
                r#"{"accessToken":"eyJhbGciOiJIUzI1NiJ9.private.signature"}"#,
            ),
        ];

        for (pending_provider, input, expected) in cases {
            let mut state = TuiState::new(
                "glm-5.1".to_string(),
                model_context_window("glm-5.1"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            if let Some(provider) = pending_provider {
                state.apply_event(AgentEvent::LoginInputMode {
                    provider: Some(provider.to_string()),
                });
            }
            handle_paste(&mut state, input.to_string());

            assert!(state.input.is_empty());
            assert_eq!(state.login_input, expected);
            assert!(state.history.is_empty());
            assert!(state.pending_insert.is_empty());
            assert!(state.transcript.is_empty());
            assert!(
                state
                    .debug_events
                    .iter()
                    .all(|event| !event.contains(input))
            );
            let rendered = input_editor_text(&state).into_owned();
            assert!(!rendered.contains("secret"), "{rendered}");
            assert!(!rendered.contains("ac_private"), "{rendered}");
            assert!(rendered.chars().all(|ch| ch == '•'), "{rendered}");
            assert_eq!(input_border_style(&state).fg, Some(Color::Yellow));
            assert!(input_hint_text(&state).contains("submits locally"));

            let (submit_tx, mut submit_rx) = tokio::sync::mpsc::unbounded_channel();
            let (runtime_control_tx, mut runtime_control_rx) =
                tokio::sync::mpsc::unbounded_channel();
            let (steering_tx, mut steering_rx) = tokio::sync::mpsc::unbounded_channel();
            let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
                &submit_tx,
                &runtime_control_tx,
                &steering_tx,
                &interrupt,
            );

            match submit_rx.try_recv() {
                Ok(FromTui::LoginInput(secret)) => assert_eq!(secret, expected),
                _ => panic!("expected local-only login input"),
            }
            assert!(submit_rx.try_recv().is_err());
            assert!(runtime_control_rx.try_recv().is_err());
            assert!(steering_rx.try_recv().is_err());
            assert!(state.input.is_empty());
            assert!(state.login_input.is_empty());
            assert!(state.history.is_empty());
            assert!(state.pending_insert.is_empty());
            assert!(state.transcript.is_empty());
            assert!(
                state
                    .debug_events
                    .iter()
                    .all(|event| !event.contains(input))
            );
        }
    }

    #[test]
    fn non_secret_login_actions_remain_visible_and_use_slash_channel() {
        for action in [
            "web",
            "--web",
            "browser",
            "--browser",
            "reauth",
            "--reauth",
            "import",
            "--import",
            "reuse",
            "--reuse",
        ] {
            let mut state = TuiState::new(
                "glm-5.1".to_string(),
                model_context_window("glm-5.1"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            let command = format!("/login chatgpt {action}");
            let (submit_tx, mut submit_rx) = tokio::sync::mpsc::unbounded_channel();
            let (runtime_control_tx, mut runtime_control_rx) =
                tokio::sync::mpsc::unbounded_channel();
            let (steering_tx, mut steering_rx) = tokio::sync::mpsc::unbounded_channel();
            let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));

            for ch in command.chars() {
                handle_key(
                    &mut state,
                    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::empty()),
                    &submit_tx,
                    &runtime_control_tx,
                    &steering_tx,
                    &interrupt,
                );
            }

            assert!(state.input.is_empty());
            assert_eq!(state.login_input, command);
            assert_eq!(input_editor_text(&state), command);
            assert!(!input_is_login_secret(&state));

            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
                &submit_tx,
                &runtime_control_tx,
                &steering_tx,
                &interrupt,
            );

            match submit_rx.try_recv() {
                Ok(FromTui::Submit { text, pane_width }) => {
                    assert_eq!(text, command);
                    assert_eq!(pane_width, state.transcript_area.width);
                }
                _ => panic!("expected ordinary slash-command submission"),
            }
            assert!(submit_rx.try_recv().is_err());
            assert!(runtime_control_rx.try_recv().is_err());
            assert!(steering_rx.try_recv().is_err());
            assert!(state.input.is_empty());
            assert!(state.login_input.is_empty());
            assert!(state.history.is_empty());
            assert!(state.pending_insert.is_empty());
        }
    }

    #[test]
    fn busy_login_secret_uses_local_channel_instead_of_steering() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.input = "/login chatgpt sk-secret-token-that-should-stay-local".to_string();
        state.cursor = state.input.len();

        let (submit_tx, mut submit_rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, mut steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::empty()),
            &submit_tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(steering_rx.try_recv().is_err());
        match submit_rx.try_recv() {
            Ok(FromTui::LoginInput(secret)) => {
                assert_eq!(
                    secret,
                    "/login chatgpt sk-secret-token-that-should-stay-local"
                )
            }
            _ => panic!("expected local-only login input"),
        }
        assert!(state.input.is_empty());
        assert!(state.login_input.is_empty());
        assert!(state.history.is_empty());
        assert!(state.pending_insert.is_empty());
        assert_eq!(state.status, "authenticating locally…");
    }

    #[test]
    fn busy_paste_withholds_potential_local_secret() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        handle_paste(&mut state, "token=abcdefghijklmnopqrstuvwxyz".to_string());

        assert!(state.input.is_empty());
        assert_eq!(state.status, "local secret paste withheld");
        assert!(matches!(
            state.pending_insert.as_slice(),
            [Line_::Warn(s)] if s.contains("paste withheld")
        ));
    }

    #[tokio::test]
    async fn local_auth_async_submit_reaches_waiter_without_echo() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut sink = TuiSink {
            tx,
            live_slots: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let ui = std::thread::spawn(move || {
            let mut state = TuiState::new(
                "glm-5.1".to_string(),
                model_context_window("glm-5.1"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            apply_tui_message(&mut state, rx.blocking_recv().unwrap());
            state.local_auth_input = "local-test-secret".to_string();
            submit_local_auth_secret(&mut state);
            assert!(state.local_auth_input.is_empty());
            assert!(state.input.is_empty());
        });
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            sink.request_local_auth_secret_async("bash", "sudo auth"),
        )
        .await
        .expect("prompt responds");
        assert!(matches!(result, LocalAuthSecret::Secret(secret) if secret == "local-test-secret"));
        ui.join().unwrap();
    }

    #[tokio::test]
    async fn local_auth_async_timeout_closes_overlay_and_clears_input() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut sink = TuiSink {
            tx,
            live_slots: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let result = {
            let prompt = sink.request_local_auth_secret_async("bash", "sudo auth");
            tokio::pin!(prompt);
            tokio::select! {
                _ = &mut prompt => panic!("prompt completed without input"),
                message = rx.recv() => apply_tui_message(&mut state, message.unwrap()),
            }
            assert!(state.pending_local_auth.is_some());
            state.local_auth_input = "partial-secret".to_string();
            tokio::time::timeout(Duration::from_millis(30), prompt).await
        };
        assert!(result.is_err());
        apply_tui_message(&mut state, rx.try_recv().unwrap());
        assert!(state.pending_local_auth.is_none());
        assert!(state.local_auth_input.is_empty());
    }

    #[tokio::test]
    async fn local_auth_closed_tui_cancels_without_desktop_fallback() {
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        drop(rx);
        let mut sink = TuiSink {
            tx,
            live_slots: Arc::new(tokio::sync::Semaphore::new(1)),
        };
        assert!(matches!(
            sink.request_local_auth_secret_async("bash", "sudo auth")
                .await,
            LocalAuthSecret::Canceled
        ));
    }

    #[test]
    fn local_auth_stale_cancel_and_closed_request_preserve_new_prompt() {
        let mut state = TuiState::new(
            "glm-5.1".into(),
            model_context_window("glm-5.1"),
            ".".into(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let old = Arc::new(());
        let active = Arc::new(());
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        apply_tui_message(
            &mut state,
            ToTui::AsyncLocalAuthSecretRequest {
                tool: "bash".into(),
                message: "active".into(),
                responder: tx,
                request: active,
            },
        );
        state.local_auth_input = "secret".into();
        apply_tui_message(&mut state, ToTui::CancelLocalAuth(old.clone()));
        let (tx, closed) = tokio::sync::oneshot::channel();
        drop(closed);
        apply_tui_message(
            &mut state,
            ToTui::AsyncLocalAuthSecretRequest {
                tool: "bash".into(),
                message: "obsolete".into(),
                responder: tx,
                request: old,
            },
        );
        assert_eq!(state.pending_local_auth.as_ref().unwrap().message, "active");
        assert_eq!(state.local_auth_input, "secret");
        // No receiver is polling: submission must not block the render thread.
        submit_local_auth_secret(&mut state);
        let response = rx.try_recv().expect("nonblocking response queued");
        assert!(matches!(&response.0, LocalAuthSecret::Secret(secret) if secret == "secret"));
        assert!(state.local_auth_input.is_empty());
    }

    #[test]
    fn local_auth_rejects_multiline_and_oversize_paste_without_changing_secret() {
        let mut state = TuiState::new(
            "glm-5.1".into(),
            model_context_window("glm-5.1"),
            ".".into(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        queue_local_auth_secret_request(&mut state, "bash".into(), "sudo".into(), tx);
        state.local_auth_input = "existing".into();
        for paste in [
            "first\nsecond\n".into(),
            "bad\0secret".into(),
            "x".repeat(501),
        ] {
            handle_paste(&mut state, paste);
            assert_eq!(state.local_auth_input, "existing");
            assert!(state.pending_local_auth.is_some());
            assert!(rx.try_recv().is_err());
        }
        state.local_auth_input = "x".repeat(499);
        handle_local_auth_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('é'), KeyModifiers::NONE),
        );
        assert_eq!(state.local_auth_input.len(), 499);
        handle_local_auth_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE),
        );
        assert_eq!(state.local_auth_input.len(), 500);
        handle_local_auth_key(
            &mut state,
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
        );
        assert_eq!(state.local_auth_input.len(), 499);
    }

    #[test]
    fn local_auth_submit_sends_secret_only_to_responder() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        queue_local_auth_secret_request(
            &mut state,
            "bash".to_string(),
            "sudo auth".to_string(),
            tx,
        );
        state.local_auth_input = "hunter2".to_string();

        submit_local_auth_secret(&mut state);

        match rx.try_recv().expect("local auth response") {
            LocalAuthSecret::Secret(secret) => assert_eq!(secret, "hunter2"),
            LocalAuthSecret::Canceled | LocalAuthSecret::Unavailable => {
                panic!("expected submitted secret")
            }
        }
        assert!(state.local_auth_input.is_empty());
        assert!(state.pending_local_auth.is_none());
        assert!(state.input.is_empty());
        assert_eq!(state.status, "local auth submitted for bash");
    }

    #[test]
    fn local_auth_paste_without_newline_stays_in_masked_prompt() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        queue_local_auth_secret_request(&mut state, "git".to_string(), "git auth".to_string(), tx);

        handle_paste(&mut state, "github_pat_testtoken".to_string());

        assert_eq!(state.local_auth_input, "github_pat_testtoken");
        assert!(state.pending_local_auth.is_some());
        assert!(state.input.is_empty());
        assert!(rx.try_recv().is_err());
        assert_eq!(state.status, "local auth input updated; Enter submits");
    }

    #[test]
    fn local_auth_paste_with_newline_submits_secret_only_to_responder() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        queue_local_auth_secret_request(&mut state, "git".to_string(), "git auth".to_string(), tx);

        handle_paste(&mut state, "github_pat_testtoken\n".to_string());

        match rx.try_recv().expect("local auth response") {
            LocalAuthSecret::Secret(secret) => assert_eq!(secret, "github_pat_testtoken"),
            LocalAuthSecret::Canceled | LocalAuthSecret::Unavailable => {
                panic!("expected submitted secret")
            }
        }
        assert!(state.local_auth_input.is_empty());
        assert!(state.pending_local_auth.is_none());
        assert!(state.input.is_empty());
        assert_eq!(state.status, "local auth submitted for git");
    }

    #[test]
    fn local_auth_ctrl_v_explains_terminal_paste_shortcut() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        queue_local_auth_secret_request(&mut state, "git".to_string(), "git auth".to_string(), tx);
        let (submit_tx, _submit_rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL),
            &submit_tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(state.pending_local_auth.is_some());
        assert!(state.local_auth_input.is_empty());
        assert!(rx.try_recv().is_err());
        assert!(state.status.contains("Ctrl+Shift+V"), "{}", state.status);
    }

    #[test]
    fn local_auth_replacement_cancels_previous_and_clears_input() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (first_tx, first_rx) = std::sync::mpsc::sync_channel(1);
        let (second_tx, _second_rx) = std::sync::mpsc::sync_channel(1);
        queue_local_auth_secret_request(
            &mut state,
            "bash".to_string(),
            "first".to_string(),
            first_tx,
        );
        state.local_auth_input = "typed-secret".to_string();

        queue_local_auth_secret_request(
            &mut state,
            "bash".to_string(),
            "second".to_string(),
            second_tx,
        );

        assert!(matches!(
            first_rx.try_recv().expect("first prompt canceled"),
            LocalAuthSecret::Canceled
        ));
        assert!(state.local_auth_input.is_empty());
        assert_eq!(
            state
                .pending_local_auth
                .as_ref()
                .map(|pending| pending.message.as_str()),
            Some("second")
        );
    }

    #[test]
    fn local_auth_submit_failure_clears_input_and_unblocks_overlay() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        drop(rx);
        queue_local_auth_secret_request(
            &mut state,
            "bash".to_string(),
            "sudo auth".to_string(),
            tx,
        );
        state.local_auth_input = "hunter2".to_string();

        submit_local_auth_secret(&mut state);

        assert!(state.local_auth_input.is_empty());
        assert!(state.pending_local_auth.is_none());
        assert_eq!(state.status, "local auth unavailable for bash");
    }

    #[test]
    fn slash_completion_arrows_scroll_past_visible_window() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "/".to_string();
        state.cursor = state.input.len();

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        for _ in 0..SLASH_COMPLETION_MAX_VISIBLE {
            handle_key(
                &mut state,
                KeyEvent::new(KeyCode::Down, KeyModifiers::empty()),
                &tx,
                &runtime_control_tx,
                &steering_tx,
                &interrupt,
            );
        }

        assert_eq!(state.slash_acomp_sel, Some(SLASH_COMPLETION_MAX_VISIBLE));
        assert_eq!(state.slash_acomp_scroll, 1);
    }

    #[test]
    fn slash_completion_tab_accepts_arrow_selection() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "/".to_string();
        state.cursor = state.input.len();

        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Down, KeyModifiers::empty()),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Tab, KeyModifiers::empty()),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert_eq!(state.input, SLASH_COMMANDS[1].name);
        assert_eq!(state.cursor, state.input.len());
        assert_eq!(state.slash_acomp_sel, Some(0));
        assert_eq!(state.slash_acomp_scroll, 0);
    }

    #[test]
    fn tab_cycles_effort_when_not_completing_slash_command() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "regular prompt".to_string();
        state.cursor = state.input.len();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Tab, KeyModifiers::empty()),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(matches!(rx.try_recv(), Ok(FromTui::CycleEffort(1))));
        assert_eq!(state.input, "regular prompt");
    }

    #[test]
    fn tab_queues_runtime_effort_when_busy_and_not_completing_slash_command() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.input = "regular prompt".to_string();
        state.cursor = state.input.len();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (runtime_control_tx, mut runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Tab, KeyModifiers::empty()),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(rx.try_recv().is_err());
        assert_eq!(
            runtime_control_rx.try_recv().ok().as_deref(),
            Some("/effort next")
        );
        assert_eq!(state.status, "runtime control queued");
        assert_eq!(state.input, "regular prompt");
    }

    #[test]
    fn backtab_cycles_effort_when_not_completing_slash_command() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "regular prompt".to_string();
        state.cursor = state.input.len();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(matches!(rx.try_recv(), Ok(FromTui::CycleEffort(-1))));
        assert_eq!(state.input, "regular prompt");
    }

    #[test]
    fn backtab_queues_runtime_effort_when_busy_and_not_completing_slash_command() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.input = "regular prompt".to_string();
        state.cursor = state.input.len();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (runtime_control_tx, mut runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(rx.try_recv().is_err());
        assert_eq!(
            runtime_control_rx.try_recv().ok().as_deref(),
            Some("/effort prev")
        );
        assert_eq!(state.status, "runtime control queued");
        assert_eq!(state.input, "regular prompt");
    }

    #[test]
    fn ctrl_e_queues_runtime_effort_when_busy() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (runtime_control_tx, mut runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(rx.try_recv().is_err());
        assert_eq!(
            runtime_control_rx.try_recv().ok().as_deref(),
            Some("/effort next")
        );
        assert_eq!(state.status, "runtime control queued");
    }

    #[test]
    fn tab_falls_back_to_effort_when_slash_has_no_completion() {
        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "/definitely-no-such-command".to_string();
        state.cursor = state.input.len();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Tab, KeyModifiers::empty()),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );

        assert!(matches!(rx.try_recv(), Ok(FromTui::CycleEffort(1))));
        assert_eq!(state.input, "/definitely-no-such-command");
    }

    #[test]
    fn slash_popup_layout_stays_inside_inline_viewport() {
        let area = ratatui::layout::Rect::new(0, 10, 92, 7);
        let input_area = ratatui::layout::Rect::new(0, 13, 92, 3);
        let completions: Vec<SlashCompletion> = SLASH_COMMANDS
            .iter()
            .map(|cmd| SlashCompletion {
                text: cmd.name.to_string(),
                hint: cmd.help.to_string(),
            })
            .collect();

        let layout = slash_popup_layout(area, input_area, &completions).expect("popup layout");

        assert!(layout.visible_count > 0);
        assert!(layout.rect.x >= area.x);
        assert!(layout.rect.y >= area.y);
        assert!(layout.rect.x.saturating_add(layout.rect.width) <= area.x + area.width);
        assert!(layout.rect.y.saturating_add(layout.rect.height) <= area.y + area.height);
    }

    #[test]
    fn slash_popup_layout_clamps_width_when_input_is_indented() {
        let area = ratatui::layout::Rect::new(0, 0, 30, 8);
        let input_area = ratatui::layout::Rect::new(4, 3, 26, 4);
        let completions = vec![SlashCompletion {
            text: "/provider anthropic/claude-opus-4-5".to_string(),
            hint: "very long provider/model hint".to_string(),
        }];

        let layout = slash_popup_layout(area, input_area, &completions).expect("popup layout");

        assert_eq!(layout.rect.x, 5);
        assert!(layout.rect.width <= area.width.saturating_sub(5));
    }

    #[test]
    fn slash_input_draw_survives_offset_inline_viewport() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let backend = TestBackend::new(92, 40);
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(VIEWPORT_HEIGHT),
            },
        )
        .expect("terminal");

        terminal
            .insert_before(30, |buf| {
                let filler = Paragraph::new(Text::from(vec![Line::from(" "); 30]));
                Widget::render(filler, buf.area, buf);
            })
            .expect("insert_before");

        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            "/home/fixture-user/Documents/Projects/dext".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.input = "/".to_string();
        state.cursor = state.input.len();
        state.reset_slash_completion_selection();

        let mut seen_area = None;
        terminal
            .draw(|f| {
                seen_area = Some(f.area());
                draw(f, &mut state);
            })
            .expect("draw slash input");

        let area = seen_area.expect("frame area");
        assert_eq!(area.width, 92);
        assert_eq!(area.height, VIEWPORT_HEIGHT);
        assert!(area.y > 0);
    }

    #[test]
    fn startup_welcome_keeps_a_blank_row_after_cli_diagnostics() {
        use ratatui::backend::TestBackend;
        use ratatui::layout::Position;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let seed = std::iter::once(format!("{:<120}", "[approval] profile always (source CLI)"))
            .chain(std::iter::once(format!(
                "{:<120}",
                "[sandbox] profile danger-full-access"
            )))
            .chain(std::iter::repeat_n(" ".repeat(120), 18))
            .collect::<Vec<_>>();
        let mut backend = TestBackend::with_lines(seed);
        backend
            .set_cursor_position(Position::new(0, 2))
            .expect("diagnostic cursor");
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(8),
            },
        )
        .expect("terminal");
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Always,
            ThinkingEffort::Medium,
        );
        let banner = welcome_banner(
            ".",
            "test-model",
            ThinkingEffort::Medium,
            ApprovalProfile::Always,
            0,
            None,
            0,
        );

        queue_welcome_banner(&mut state, banner);
        assert!(matches!(
            state.pending_insert.as_slice(),
            [Line_::Blank, Line_::Banner(_)]
        ));
        let size = terminal.size().expect("terminal size");
        let width = transcript_pane_width(size.width, size.height, &state);
        flush_pending_insert(&mut terminal, &mut state, width).expect("flush welcome");

        let buffer = terminal.backend().buffer();
        let row = |y| {
            (0..120)
                .map(|x| buffer[(x, y)].symbol())
                .collect::<String>()
        };
        assert_eq!(row(0).trim_end(), "[approval] profile always (source CLI)");
        assert_eq!(row(1).trim_end(), "[sandbox] profile danger-full-access");
        assert_eq!(row(2).trim(), "");
        assert!(row(3).starts_with(" ◆ Dext  v"), "{}", row(3));
    }

    #[test]
    fn flush_does_not_rebuild_when_later_read_file_matches_previous_batch() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let backend = TestBackend::new(120, 20);
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(8),
            },
        )
        .expect("terminal");
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let banner = welcome_banner(
            "/home/fixture-user/Documents/Projects/dext",
            "test-model",
            ThinkingEffort::Medium,
            ApprovalProfile::Always,
            5,
            Some("main"),
            0,
        );
        state.queue(Line_::Banner(banner));
        let size = terminal.size().expect("terminal size");
        let width = transcript_pane_width(size.width, size.height, &state);
        flush_pending_insert(&mut terminal, &mut state, width).expect("flush banner");

        let mut first = vec![tool_line(
            "#1.44",
            "read_file",
            "read_file: src/main.rs (offset=6410, limit=2)",
            Some(true),
            "6410\talpha\n6411\tbravo\n",
        )];
        flush_prepared_items(&mut terminal, &mut state, &mut first, width).expect("flush first");
        let mut second = vec![tool_line(
            "#1.45",
            "read_file",
            "read_file: src/main.rs (offset=6412, limit=2)",
            Some(true),
            "6412\tcharlie\n6413\tdelta\n",
        )];
        flush_prepared_items(&mut terminal, &mut state, &mut second, width).expect("flush second");

        assert_eq!(state.transcript.len(), 3);
        assert!(matches!(state.transcript[0], Line_::Banner(_)));
        assert!(matches!(state.transcript[1], Line_::Tool { .. }));
        assert!(matches!(state.transcript[2], Line_::Tool { .. }));
        assert!(!state.transcript_needs_rebuild);
    }

    #[test]
    fn failed_pending_insert_retries_prepared_batch_without_merging_new_output() {
        use ratatui::backend::{ClearType, TestBackend, WindowSize};
        use ratatui::buffer::Cell;
        use ratatui::layout::{Position, Size};
        use ratatui::{Terminal, TerminalOptions, Viewport};

        struct FailOnceClearBackend {
            inner: TestBackend,
            fail_clear: bool,
        }

        impl Backend for FailOnceClearBackend {
            type Error = io::Error;

            fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
            where
                I: Iterator<Item = (u16, u16, &'a Cell)>,
            {
                self.inner.draw(content).map_err(|error| match error {})
            }

            fn append_lines(&mut self, n: u16) -> io::Result<()> {
                self.inner.append_lines(n).map_err(|error| match error {})
            }

            fn hide_cursor(&mut self) -> io::Result<()> {
                self.inner.hide_cursor().map_err(|error| match error {})
            }

            fn show_cursor(&mut self) -> io::Result<()> {
                self.inner.show_cursor().map_err(|error| match error {})
            }

            fn get_cursor_position(&mut self) -> io::Result<Position> {
                self.inner
                    .get_cursor_position()
                    .map_err(|error| match error {})
            }

            fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
                self.inner
                    .set_cursor_position(position)
                    .map_err(|error| match error {})
            }

            fn clear(&mut self) -> io::Result<()> {
                self.inner.clear().map_err(|error| match error {})
            }

            fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
                if std::mem::replace(&mut self.fail_clear, false) {
                    Err(io::Error::other("injected clear failure"))
                } else {
                    self.inner
                        .clear_region(clear_type)
                        .map_err(|error| match error {})
                }
            }

            fn size(&self) -> io::Result<Size> {
                self.inner.size().map_err(|error| match error {})
            }

            fn window_size(&mut self) -> io::Result<WindowSize> {
                self.inner.window_size().map_err(|error| match error {})
            }

            fn flush(&mut self) -> io::Result<()> {
                self.inner.flush().map_err(|error| match error {})
            }
        }

        let backend = FailOnceClearBackend {
            inner: TestBackend::new(80, 20),
            fail_clear: true,
        };
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(8),
            },
        )
        .expect("terminal");
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.pending_insert = vec![
            tool_line(
                "#1.44",
                "read_file",
                "read_file: src/main.rs (offset=6410, limit=2)",
                Some(true),
                "6410\talpha\n6411\tbravo\n",
            ),
            tool_line(
                "#1.45",
                "read_file",
                "read_file: src/main.rs (offset=6412, limit=2)",
                Some(true),
                "6412\tcharlie\n6413\tdelta\n",
            ),
        ];

        let error = flush_pending_insert(&mut terminal, &mut state, 80)
            .expect_err("injected clear failure must escape");

        assert!(error.to_string().contains("injected clear failure"));
        assert!(state.transcript.is_empty());
        assert!(state.pending_insert.is_empty());
        assert!(matches!(
            state.prepared_insert_retry.as_slice(),
            [Line_::Tool {
                group_count: 2,
                group_chunks,
                ..
            }] if group_chunks.len() == 2
        ));

        state.apply_event(AgentEvent::ThinkingDelta(
            "sealed reasoning\nopen tail".to_string(),
        ));
        state.apply_event(AgentEvent::ThinkingBlockComplete(
            "sealed reasoning\nopen tail".to_string(),
        ));
        state.queue(tool_line(
            "#1.46",
            "read_file",
            "read_file: src/main.rs (offset=6414, limit=2)",
            Some(true),
            "6414\techo\n6415\tfoxtrot\n",
        ));
        assert_eq!(state.prepared_insert_retry.len(), 1);
        assert!(matches!(
            state.pending_insert.as_slice(),
            [
                Line_::ThinkingGap { .. },
                Line_::ThinkingUnit { text, .. },
                Line_::ThinkingUnit { text: tail, .. },
                Line_::ThinkingGap { .. },
                Line_::Tool { group_count: 1, .. }
            ] if text == "sealed reasoning" && tail == "open tail"
        ));

        flush_pending_insert(&mut terminal, &mut state, 80).expect("retry prepared batch");

        assert!(state.prepared_insert_retry.is_empty());
        assert!(state.pending_insert.is_empty());
        assert!(matches!(
            state.transcript.as_slice(),
            [
                Line_::Tool { group_count: 2, .. },
                Line_::ThinkingGap { .. },
                Line_::ThinkingUnit { text, .. },
                Line_::ThinkingUnit { text: tail, .. },
                Line_::ThinkingGap { .. },
                Line_::Tool { group_count: 1, .. }
            ] if text == "sealed reasoning" && tail == "open tail"
        ));
    }

    #[test]
    fn zero_sized_or_status_only_terminal_defers_pending_insert_until_recovery() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        for minimized_height in [0, 1] {
            let backend = TestBackend::new(80, minimized_height);
            let mut terminal = Terminal::with_options(
                backend,
                TerminalOptions {
                    viewport: Viewport::Inline(8),
                },
            )
            .expect("terminal");
            let mut state = TuiState::new(
                "test-model".to_string(),
                model_context_window("test-model"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            state.queue(Line_::Assistant {
                text: "defer while minimized".to_string(),
                dim_prefix: false,
            });

            let width =
                current_transcript_pane_width(&mut terminal, &state).expect("minimized pane width");
            assert_eq!(width, 0);
            flush_pending_insert(&mut terminal, &mut state, width)
                .expect("minimized flush must defer");
            assert!(state.transcript.is_empty());
            assert!(matches!(
                state.pending_insert.as_slice(),
                [Line_::Assistant { text, .. }] if text == "defer while minimized"
            ));

            terminal.backend_mut().resize(80, 20);
            terminal.autoresize().expect("restore terminal size");
            let width =
                current_transcript_pane_width(&mut terminal, &state).expect("restored width");
            flush_pending_insert(&mut terminal, &mut state, width).expect("flush after restore");
            assert!(state.pending_insert.is_empty());
            assert!(matches!(
                state.transcript.as_slice(),
                [Line_::Assistant { text, .. }] if text == "defer while minimized"
            ));
        }
    }

    #[test]
    fn replay_deferred_after_mid_frame_minimize_remains_required() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let backend = TestBackend::new(80, 20);
        let mut terminal = Terminal::with_options(
            ReplayBackend::new(backend),
            TerminalOptions {
                viewport: Viewport::Inline(8),
            },
        )
        .expect("terminal");
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.queue(Line_::Assistant {
            text: "logical history survives minimize".to_string(),
            dim_prefix: false,
        });
        let width = current_transcript_pane_width(&mut terminal, &state).expect("initial width");
        flush_pending_insert(&mut terminal, &mut state, width).expect("initial flush");
        state.transcript_needs_rebuild = true;

        terminal.backend_mut().inner.resize(80, 0);
        rebuild_transcript_from_origin(&mut terminal, &mut state, width)
            .expect("zero-height replay must defer");

        assert_eq!(state.transcript_rendered_width, width);
        assert!(state.transcript_needs_rebuild);
        assert!(transcript_requires_rebuild(&state, width));
        assert_eq!(state.transcript.len(), 1);

        terminal.backend_mut().inner.resize(80, 20);
        terminal.autoresize().expect("restore terminal size");
        rebuild_transcript_from_origin(&mut terminal, &mut state, width).expect("restored replay");
        assert!(!state.transcript_needs_rebuild);
        assert!(!transcript_requires_rebuild(&state, width));
    }

    #[test]
    fn transcript_height_matches_word_wrapping() {
        let text = Text::from("123456 123456 123456");
        assert_eq!(text_visual_height(&text, 10), 3);
    }

    #[test]
    fn transcript_chunking_preserves_long_wrapped_output() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let terminal = || {
            Terminal::with_options(
                TestBackend::new(50, 12),
                TerminalOptions {
                    viewport: Viewport::Inline(6),
                },
            )
            .expect("terminal")
        };
        let cases = [
            (0..80)
                .map(|index| format!("line {index:02} with enough text to verify wrapped chunks"))
                .collect::<Vec<_>>()
                .join("\n"),
            (0..240)
                .map(|index| format!("word{index:03}"))
                .collect::<Vec<_>>()
                .join(" "),
        ];

        for source in cases {
            let item = Line_::Assistant {
                text: source,
                dim_prefix: false,
            };
            let mut reference_terminal = terminal();
            let mut reference_state = TuiState::new(
                "test-model".to_string(),
                model_context_window("test-model"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            let width = current_transcript_pane_width(&mut reference_terminal, &reference_state)
                .expect("reference width");
            let render_width = transcript_render_width(width);
            let (text, height) = cached_transcript_render(&mut reference_state, &item, width);
            reference_terminal
                .insert_before(height, |buf| {
                    let area = Rect {
                        width: render_width.min(buf.area.width),
                        ..buf.area
                    };
                    Widget::render(Paragraph::new(text).wrap(Wrap { trim: false }), area, buf);
                })
                .expect("reference insert");

            let mut chunked_terminal = terminal();
            let mut chunked_state = TuiState::new(
                "test-model".to_string(),
                model_context_window("test-model"),
                ".".to_string(),
                ApprovalProfile::Ask,
                ThinkingEffort::Medium,
            );
            let mut tint = false;
            let chunk_rows = chunked_terminal.size().expect("chunk terminal size").height;
            insert_transcript_items(
                &mut chunked_terminal,
                &mut chunked_state,
                std::slice::from_ref(&item),
                width,
                chunk_rows,
                &mut tint,
            )
            .expect("chunked insert");

            assert_eq!(
                chunked_terminal.backend().scrollback(),
                reference_terminal.backend().scrollback()
            );
            assert_eq!(
                chunked_terminal.backend().buffer(),
                reference_terminal.backend().buffer()
            );
        }
    }

    #[test]
    fn every_effective_transcript_width_change_requires_rebuild() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );

        assert!(!transcript_requires_rebuild(&state, 60));
        state.transcript.push(Line_::Assistant {
            text: "history".to_string(),
            dim_prefix: false,
        });
        state.transcript_rendered_width = 90;
        assert!(!transcript_requires_rebuild(&state, 0));
        assert!(transcript_requires_rebuild(&state, 60));
        state.transcript_rendered_width = 60;
        assert!(!transcript_requires_rebuild(&state, 60));
        state.transcript_needs_rebuild = true;
        assert!(transcript_requires_rebuild(&state, 60));
    }

    #[test]
    fn width_change_rebuilds_complete_logical_transcript_before_pending_output() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let backend = TestBackend::new(90, 20);
        let mut terminal = Terminal::with_options(
            ReplayBackend::new(backend),
            TerminalOptions {
                viewport: Viewport::Inline(8),
            },
        )
        .expect("terminal");
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        for index in 0..30 {
            state.queue(Line_::Assistant {
                text: format!(
                    "block {index} lorem ipsum dolor sit amet consectetur adipiscing elit"
                ),
                dim_prefix: false,
            });
        }
        let wide = current_transcript_pane_width(&mut terminal, &state).expect("wide width");
        flush_pending_insert(&mut terminal, &mut state, wide).expect("wide flush");
        assert!(terminal.backend().inner.scrollback().area.height > 0);
        let logical_blocks = state.transcript.len();

        terminal.backend_mut().inner.resize(52, 20);
        let narrow = current_transcript_pane_width(&mut terminal, &state).expect("narrow width");
        assert!(transcript_requires_rebuild(&state, narrow));
        state.queue(Line_::Assistant {
            text: "queued during resize 界🙂 café".to_string(),
            dim_prefix: false,
        });

        rebuild_transcript_from_origin(&mut terminal, &mut state, narrow)
            .expect("full narrow rebuild");
        flush_pending_insert(&mut terminal, &mut state, narrow).expect("pending narrow flush");

        assert_eq!(state.transcript_rendered_width, narrow);
        assert!(!state.transcript_needs_rebuild);
        assert!(!transcript_requires_rebuild(&state, narrow));
        assert_eq!(state.transcript.len(), logical_blocks + 2);
        let rendered = terminal
            .backend()
            .inner
            .scrollback()
            .content
            .iter()
            .chain(terminal.backend().inner.buffer().content.iter())
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("block 0"), "{rendered}");
        assert!(rendered.contains("block 29"), "{rendered}");
        assert!(rendered.contains("queued during resize"), "{rendered}");
        assert!(rendered.contains('界'), "{rendered}");
        assert!(rendered.contains('🙂'), "{rendered}");
    }

    #[test]
    fn simultaneous_width_and_height_shrink_replays_from_origin() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let backend = TestBackend::new(90, 20);
        let mut terminal = Terminal::with_options(
            ReplayBackend::new(backend),
            TerminalOptions {
                viewport: Viewport::Inline(8),
            },
        )
        .expect("terminal");
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        for index in 0..40 {
            state.queue(Line_::Assistant {
                text: format!("full-screen shrink block {index:02} with wrapped text"),
                dim_prefix: false,
            });
        }
        let wide = current_transcript_pane_width(&mut terminal, &state).expect("wide width");
        flush_pending_insert(&mut terminal, &mut state, wide).expect("wide flush");
        let logical_len = state.transcript.len();

        terminal.backend_mut().inner.resize(36, 6);
        let narrow = current_transcript_pane_width(&mut terminal, &state).expect("narrow width");
        assert!(transcript_requires_rebuild(&state, narrow));
        rebuild_transcript_from_origin(&mut terminal, &mut state, narrow)
            .expect("full-screen rebuild");

        assert_eq!(state.transcript.len(), logical_len);
        assert_eq!(state.transcript_rendered_width, narrow);
        assert_eq!(terminal.get_frame().area().top(), 0);
        assert_eq!(terminal.get_frame().area().height, 6);
        assert!(terminal.backend().inner.scrollback().area.height > 0);
        let rendered = terminal
            .backend()
            .inner
            .scrollback()
            .content
            .iter()
            .chain(terminal.backend().inner.buffer().content.iter())
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("block 00"), "{rendered}");
        assert!(rendered.contains("block 39"), "{rendered}");
    }

    #[test]
    fn render_transcript_bottom_aligns_live_indicator() {
        use ratatui::backend::TestBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let backend = TestBackend::new(40, 12);
        let mut terminal = Terminal::with_options(
            backend,
            TerminalOptions {
                viewport: Viewport::Inline(6),
            },
        )
        .expect("terminal");

        let mut state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            "/home/fixture-user/Documents/Projects/dext".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.agent_busy = true;
        state.status = "waiting".to_string();

        terminal
            .draw(|f| {
                let transcript_area = Rect::new(0, 0, 40, 6);
                render_transcript(f, &mut state, transcript_area);
            })
            .expect("draw transcript");

        assert!(state.live_indicator_visible);
        assert_eq!(state.live_indicator_top_padding, 5);
        assert_eq!(state.live_indicator_line_layout, Some((5, 6)));
    }

    #[test]
    fn sticky_footer_regression_tall_viewport() {
        let state = TuiState::new(
            "glm-5.1".to_string(),
            model_context_window("glm-5.1"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let area = ratatui::layout::Rect::new(0, 0, 60, 40);
        let layout = compute_layout(area, &state);

        assert_eq!(
            layout.input_area.y + layout.input_area.height,
            layout.status_area.y,
            "input area must sit directly above status"
        );
        assert_eq!(
            layout.status_area.y + layout.status_area.height,
            area.y + area.height,
            "status must sit at the bottom edge"
        );
        assert!(
            layout.input_area.height >= 3,
            "input needs at least 3 rows (border + content + hint)"
        );
    }

    #[test]
    fn md_separator_row_detects_standard() {
        assert!(is_md_separator_row("| --- | --- |"));
        assert!(is_md_separator_row("|-----|-----|"));
        assert!(is_md_separator_row("|:---|---:|"));
        assert!(is_md_separator_row("| :---: | ---: | --- |"));
        assert!(!is_md_separator_row("| Header | Value |"));
        assert!(!is_md_separator_row("no pipes here"));
    }

    #[test]
    fn ascii_border_row_detects_standard() {
        assert!(is_ascii_border_row("+---+---+"));
        assert!(is_ascii_border_row("+------+-------+"));
        assert!(!is_ascii_border_row("|---+---|"));
        assert!(!is_ascii_border_row("| data | more |"));
        assert!(!is_ascii_border_row("+ab+cd+"));
    }

    #[test]
    fn parse_md_table_extracts_header_and_rows() {
        let input = "| Name | Age |\n| --- | --- |\n| Alice | 30 |\n| Bob | 25 |";
        let lines: Vec<&str> = input.lines().collect();
        let table = parse_table_lines(&lines).expect("should parse");
        assert_eq!(table.rows.len(), 3);
        assert_eq!(table.header_rows, 1);
        assert_eq!(table.alignments.len(), 2);
        assert_eq!(table.rows[0], vec!["Name", "Age"]);
        assert_eq!(table.rows[1], vec!["Alice", "30"]);
        assert_eq!(table.rows[2], vec!["Bob", "25"]);
    }

    #[test]
    fn parse_md_table_supports_escaped_pipes() {
        let input = "| Name | Note |\n| --- | --- |\n| dext | uses \\| safely |";
        let lines: Vec<&str> = input.lines().collect();
        let table = parse_table_lines(&lines).expect("should parse");
        assert_eq!(table.rows[1], vec!["dext", "uses | safely"]);
    }

    #[test]
    fn parse_ascii_table_extracts_rows() {
        let input =
            "+------+-----+\n| Name | Age |\n+------+-----+\n| Eve  | 28  |\n+------+-----+";
        let lines: Vec<&str> = input.lines().collect();
        let table = parse_table_lines(&lines).expect("should parse");
        assert_eq!(table.rows.len(), 2);
        assert_eq!(table.header_rows, 1);
        assert_eq!(table.rows[0], vec!["Name", "Age"]);
        assert_eq!(table.rows[1], vec!["Eve", "28"]);
    }

    #[test]
    fn parse_ascii_table_without_header_separator_has_no_header_row() {
        let input = "+-----+\n| a |\n+-----+";
        let lines: Vec<&str> = input.lines().collect();
        let table = parse_table_lines(&lines).expect("should parse");
        assert_eq!(table.header_rows, 0);
    }

    #[test]
    fn table_grid_widths_require_room_for_true_borders() {
        let table = ParsedTable {
            rows: vec![vec!["a".into(), "b".into(), "c".into()]],
            header_rows: 0,
            alignments: vec![
                TableColumnAlignment::Left,
                TableColumnAlignment::Left,
                TableColumnAlignment::Left,
            ],
        };
        assert!(table_grid_widths(&table, 20).is_some());
        assert!(table_grid_widths(&table, 18).is_none());
    }

    #[test]
    fn render_table_text_produces_bold_header_with_borders() {
        let table = ParsedTable {
            rows: vec![
                vec!["Key".into(), "Value".into()],
                vec!["name".into(), "dext".into()],
            ],
            header_rows: 1,
            alignments: vec![TableColumnAlignment::Left, TableColumnAlignment::Left],
        };
        let rendered = render_table_lines(&table, Style::default(), 120);
        let flat = rendered
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        assert!(!flat.is_empty(), "should have rows");
        assert!(
            flat[0].starts_with('┌') && flat[0].ends_with('┐'),
            "table should start with a top border: {flat:?}"
        );
        assert!(
            flat.last()
                .is_some_and(|line| line.starts_with('└') && line.ends_with('┘')),
            "table should end with a bottom border: {flat:?}"
        );
        let header_line = flat
            .iter()
            .find(|line| line.contains("Key") && line.contains("Value"))
            .expect("header row");
        assert!(
            header_line.starts_with('│') && header_line.ends_with('│'),
            "header row should be inside side borders: {flat:?}"
        );
        assert!(
            flat.iter()
                .any(|line| line.contains("name") && line.contains("dext")),
            "data row should contain name/dext: {flat:?}"
        );

        let header_style = rendered
            .iter()
            .find(|line| line.spans.iter().any(|span| span.content.contains("Key")))
            .and_then(|line| {
                line.spans
                    .iter()
                    .find(|span| span.content.contains("Key"))
                    .map(|span| span.style)
            })
            .expect("header span");
        assert!(
            header_style.fg.is_none() || header_style.fg == Some(Color::Reset),
            "header fg should inherit terminal default/reset: {header_style:?}"
        );
        assert!(header_style.add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn markdown_text_renders_generic_status_table_with_borders_and_surrounding_prose() {
        let input =
            "## Results\n\n| Tool | Status |\n| --- | ------ |\n| rg | ok |\n| fd | ok |\n\nDone.";
        let text = markdown_text(input, Style::default(), 120);
        let flat = flatten_lines(&text);
        let joined = flat.join("\n");
        assert!(
            flat.iter()
                .any(|line| line.starts_with('┌') && line.ends_with('┐')),
            "should render table with a top border: {joined}"
        );
        assert!(
            flat.iter()
                .any(|line| line.contains("Tool") && line.contains("Status")),
            "should keep table header: {joined}"
        );
        assert!(
            flat.iter()
                .any(|line| line.contains("rg") && line.contains("PASS")),
            "{joined}"
        );
        assert!(
            flat.iter()
                .any(|line| line.contains("fd") && line.contains("PASS")),
            "{joined}"
        );
        assert!(joined.contains("Done"), "should have trailing text");
    }

    #[test]
    fn markdown_text_sanitizes_carriage_returns_before_rendering() {
        let input = "line one\rline two\r\n| Tool | Status |\n| --- | --- |\n| rg | ok |";
        let text = markdown_text(input, Style::default(), 120);
        let flat = flatten_lines(&text);
        let joined = flat.join("\n");
        assert!(joined.contains("line one"));
        assert!(joined.contains("line two"));
        assert!(flat.iter().any(|line| line.starts_with('┌')), "{joined}");
        assert!(
            flat.iter()
                .any(|line| line.contains("rg") && line.contains("PASS")),
            "{joined}"
        );
        assert!(!joined.contains('\r'));
    }

    #[test]
    fn markdown_text_unwraps_markdown_fenced_tables() {
        let input = "```md\n| A | B |\n| --- | --- |\n| 1 | 2 |\n```";
        let text = markdown_text(input, Style::default(), 120);
        let flat = flatten_lines(&text);
        let joined = flat.join("\n");
        assert!(joined.contains('┌'), "{joined}");
        assert!(joined.contains("A") && joined.contains("B"), "{joined}");
        assert!(joined.contains("1") && joined.contains("2"), "{joined}");
        assert!(!joined.contains("```"), "{joined}");
    }

    #[test]
    fn markdown_text_unwraps_markdown_fenced_tables_with_attributes() {
        let input = "```{.markdown}\n| A | B |\n| --- | --- |\n| 1 | 2 |\n```";
        let text = markdown_text(input, Style::default(), 120);
        let joined = flatten_lines(&text).join("\n");
        assert!(joined.contains('┌'), "{joined}");
        assert!(joined.contains("A") && joined.contains("B"), "{joined}");
        assert!(joined.contains("1") && joined.contains("2"), "{joined}");
        assert!(!joined.contains("```"), "{joined}");
    }

    #[test]
    fn markdown_text_hides_plain_text_fence_lines() {
        let input = "```text\nball\n```";
        let text = markdown_text(input, Style::default(), 120);
        let flat = flatten_lines(&text);
        assert_eq!(flat, vec!["ball"]);
    }

    #[test]
    fn markdown_text_hides_plain_text_fences_around_tables() {
        let input = "Before\n\n```text\n| A | B |\n| --- | --- |\n| 1 | 2 |\n```\n\nAfter";
        let text = markdown_text(input, Style::default(), 120);
        let flat = flatten_lines(&text);
        let joined = flat.join("\n");
        assert!(joined.contains("Before"), "{flat:?}");
        assert!(joined.contains("| A | B |"), "{flat:?}");
        assert!(joined.contains("After"), "{flat:?}");
        assert!(
            !flat.iter().any(|line| line.trim().starts_with("```")),
            "{flat:?}"
        );
        assert!(
            !flat.iter().any(|line| line.starts_with('┌')),
            "plain text fenced table should stay raw: {flat:?}"
        );
    }

    #[test]
    fn markdown_text_falls_back_on_non_table_pipe_lines() {
        let input = "some | pipe | text\nno separator here";
        let text = markdown_text(input, Style::default(), 120);
        let flat = flatten_lines(&text);
        assert!(
            !flat.iter().any(|l| l.starts_with('┌')),
            "should not render as table: {flat:?}"
        );
    }

    #[test]
    fn status_normalization_respects_header_and_preserves_regular_yes_no() {
        let input = "| Question | Answer |\n| --- | --- |\n| Enabled | Yes |\n| Disabled | No |";
        let text = markdown_text(input, Style::default(), 120);
        let joined = flatten_lines(&text).join("\n");
        assert!(joined.contains("Enabled"), "{joined}");
        assert!(joined.contains("Yes"), "{joined}");
        assert!(joined.contains("Disabled"), "{joined}");
        assert!(joined.contains("No"), "{joined}");
        assert!(!joined.contains("PASS"), "{joined}");
        assert!(!joined.contains("FAIL"), "{joined}");
    }

    #[test]
    fn status_normalization_handles_marked_up_status_header() {
        let input = "| Check | **Status** |\n| --- | --- |\n| Server | yes |\n| Cache | no |";
        let text = markdown_text(input, Style::default(), 120);
        let joined = flatten_lines(&text).join("\n");
        assert!(joined.contains("Server"), "{joined}");
        assert!(joined.contains("PASS"), "{joined}");
        assert!(joined.contains("Cache"), "{joined}");
        assert!(joined.contains("FAIL"), "{joined}");
        assert!(!joined.contains("yes"), "{joined}");
        assert!(!joined.contains("no"), "{joined}");
    }

    #[test]
    fn status_cells_use_single_terminal_safe_token() {
        let input = "| Check | Result |\n| --- | --- |\n| Server | ✅ Yes |\n| Cache | ✓ No |";
        let text = markdown_text(input, Style::default(), 120);
        let joined = flatten_lines(&text).join("\n");
        assert!(joined.contains('┌'), "{joined}");
        assert!(joined.contains("Server"), "{joined}");
        assert!(joined.contains("PASS"), "{joined}");
        assert!(joined.contains("Cache"), "{joined}");
        assert!(joined.contains("FAIL"), "{joined}");
        assert!(!joined.contains("✅"), "{joined}");
        assert!(!joined.contains("Yes"), "{joined}");
        assert!(!joined.contains("No"), "{joined}");
    }

    #[test]
    fn leading_emoji_cells_do_not_shift_right_table_border() {
        let input = "| Dimension | My best guess | Confirm? |\n| --- | --- | --- |\n| Degree | PhD | ✅ clear |\n| Field | CS / Cybersecurity / AI | ⚠️ confirm |\n| GRE | Optional/waived | ⚠️ need this |";
        let text = line_to_text(
            &Line_::Assistant {
                text: input.to_string(),
                dim_prefix: false,
            },
            120,
        );
        let flat = flatten_lines(&text);
        let joined = flat.join("\n");
        assert!(joined.contains('┌'), "{joined}");
        assert!(joined.contains("✅ clear"), "{joined}");
        assert!(joined.contains("⚠️ confirm"), "{joined}");
        assert!(joined.contains("⚠️ need this"), "{joined}");
        assert!(!joined.contains("✅  clear"), "{joined}");
        assert!(!joined.contains("⚠️  confirm"), "{joined}");
        let table_edge = |line: &str| {
            let idx = line.rfind(['┐', '┤', '┘', '│']).expect("table right edge");
            let edge = line[idx..].chars().next().expect("right edge marker");
            text_width(&line[..idx]) + text_width(&line[idx..idx + edge.len_utf8()])
        };
        let border_width = flat
            .iter()
            .find(|line| line.starts_with("│ ┌"))
            .map(|line| table_edge(line))
            .expect("top border");
        let emoji_rows = flat
            .iter()
            .filter(|line| line.starts_with("│ │") && (line.contains('✅') || line.contains('⚠')))
            .collect::<Vec<_>>();
        assert_eq!(emoji_rows.len(), 3, "{flat:?}");
        assert!(
            emoji_rows
                .iter()
                .all(|line| table_edge(line) == border_width),
            "emoji rows should keep separators and right border aligned with the table edge: {flat:?}"
        );
    }

    #[test]
    fn mixed_emoji_table_keeps_borders_aligned_across_widths() {
        // Exercises the symbol classes the user reported (🪙🧬 natural-wide emoji,
        // ⚙️☢️ VS16-presentation, 🛒). The table must keep every data row's right
        // border aligned regardless of terminal width; clip/split paths must never
        // split a multi-codepoint cluster across a boundary.
        let input = "| Theme | Tickers | Sidebar nav |\n| --- | --- | --- |\n\
            | 🪙 Commodity | FSM, KGC, WPM, AG | Commodity |\n\
            | 🧬 Biotech | VEEV, REGN, GILD, BMRN | Biotech |\n\
            | ⚙️ Reshoring | BMI, KAI, AOS, MSA | Reshoring |\n\
            | ☢️ Nuclear | CCJ, LEU, BWXT | Nuclear |\n\
            | 🛒 China | PDD, YMM, EDU, TME, JD | China |";
        for w in [40usize, 50, 58, 60, 80, 120] {
            let text = line_to_text(
                &Line_::Assistant {
                    text: input.to_string(),
                    dim_prefix: false,
                },
                w as u16,
            );
            let flat = flatten_lines(&text);
            let joined = flat.join("\n");
            // No cluster ever split: VS16 must stay glued to its base.
            assert!(
                !joined.contains("⚙ \u{fe0f}"),
                "split ⚙/VS16 at w={w}: {joined}"
            );
            assert!(
                !joined.contains("☢ \u{fe0f}"),
                "split ☢/VS16 at w={w}: {joined}"
            );
            // Emoji preserved intact.
            assert!(joined.contains('🪙'), "lost 🪙 at w={w}: {joined}");
            assert!(joined.contains("⚙️"), "lost ⚙️ at w={w}: {joined}");
            // Every line with a box edge must be no wider than the widest line.
            let max_w = flat.iter().map(|l| text_width(l)).max().unwrap_or(0);
            assert!(
                flat.iter().all(|l| text_width(l) <= max_w),
                "row exceeds table edge at w={w}: {flat:?}"
            );
        }
    }

    #[test]
    fn display_clusters_groups_vs16_and_keeps_width_terminal_correct() {
        let clusters = display_clusters("⚙️🪙☢️ab");
        let widths: Vec<usize> = clusters.iter().map(|c| c.width).collect();
        assert_eq!(widths, vec![2, 2, 2, 1, 1], "{clusters:?}");
        // VS16 is glued to its base, never its own cluster.
        assert_eq!(clusters[0].byte_len, "⚙️".len());
        assert_eq!(clusters[2].byte_len, "☢️".len());
    }

    #[test]
    fn display_clusters_unifies_zwj_family_emoji() {
        // 👨‍👩‍👧 (man + ZWJ + woman + ZWJ + girl) renders as one 2-cell family
        // glyph. Per-char width would over-count as 6; the cluster must stay whole.
        let clusters = display_clusters("👨‍👩‍👧");
        assert_eq!(
            clusters.len(),
            1,
            "family must be a single cluster: {clusters:?}"
        );
        assert_eq!(clusters[0].width, 2, "{clusters:?}");
        assert_eq!(clusters[0].byte_len, "👨‍👩‍👧".len());
    }

    #[test]
    fn display_clusters_pairs_regional_indicator_flags() {
        // 🇺🇸 = two regional indicators forming one 2-cell flag.
        let clusters = display_clusters("🇺🇸");
        assert_eq!(clusters.len(), 1, "flag must be one cluster: {clusters:?}");
        assert_eq!(clusters[0].width, 2, "{clusters:?}");
        // Two adjacent flags = two clusters, not four half-flags.
        let two = display_clusters("🇺🇸🇬🇧");
        assert_eq!(two.len(), 2, "{two:?}");
    }

    #[test]
    fn clamp_chars_plain_never_splits_emoji_cluster() {
        // Clipping must keep ⚙️ whole (drop the whole cluster, never split base
        // from its VS16), so the ellipsis lands on a cluster boundary.
        let out = clamp_chars_plain("⚙️xyz", 3);
        assert!(!out.contains('\u{fe0f}') || out.contains("⚙️"), "{out}");
        assert!(out.ends_with('…'), "{out}");
        // A cluster that fits entirely stays intact.
        assert_eq!(clamp_chars_plain("⚙️", 5), "⚙️");
    }

    #[test]
    fn split_display_cells_keeps_emoji_whole_at_boundary() {
        // Width-2 emoji at the exact boundary must not be split mid-sequence.
        let (head, tail) = split_display_cells("ab🪙cd", 3);
        assert!(!head.contains('🪙'), "split emoji into head: {head}|{tail}");
        assert_eq!(head, "ab");
    }

    #[test]
    fn clipped_emoji_bullet_lines_keep_swim_lane_border() {
        let input = "- That prevents the hidden blank cell after ✅ / ⚠️ from being emitted again and shifting the separator/right border.\n- Added regression: leading_emoji_cells_do_not_shift_right_table_border\n    - exercises actual assistant render path\n    - keeps ✅ clear, ⚠️ confirm, ⚠️ need this\n    - asserts table edge alignment stays stable on emoji rows.";
        let text = line_to_text(
            &Line_::Assistant {
                text: input.to_string(),
                dim_prefix: false,
            },
            80,
        );
        let flat = flatten_lines(&text);
        let joined = flat.join("\n");
        assert!(joined.contains("✅ / ⚠️"), "{joined}");
        assert!(joined.contains("✅ clear"), "{joined}");
        assert!(!joined.contains("✅  / ⚠️"), "{joined}");
        assert!(!joined.contains("⚠️  from"), "{joined}");
        assert!(!joined.contains("✅  clear"), "{joined}");
        assert!(!joined.contains("⚠️  confirm"), "{joined}");
        assert!(
            flat.iter()
                .filter(|line| !line.is_empty() && !line.starts_with("┌") && !line.starts_with("└"))
                .all(|line| line.starts_with("│ ") && text_width(line) <= 80),
            "body lines should keep the left swim-lane border and stay inside width: {flat:?}"
        );
    }

    #[test]
    fn overloaded_table_renders_as_bordered_table() {
        let input = "| Area | Item | Result | Value | Recommendation |\n| --- | --- | --- | --- | --- |\n| Check | Model installed | ✅ Yes | | |\n| Performance | Best observed generation | | 10.87 tok/s | |\n| Constraint | WSL currently exposes | | ~15 GiB | |\n| Next step | Increase WSL memory | | | edit ~/.wslconfig and restart WSL |";
        let text = markdown_text(input, Style::default(), 120);
        let joined = flatten_lines(&text).join("\n");
        assert!(joined.contains('┌'), "{joined}");
        assert!(joined.contains("Area"), "{joined}");
        assert!(joined.contains("Item"), "{joined}");
        assert!(joined.contains("Result"), "{joined}");
        assert!(joined.contains("Recommendation"), "{joined}");
        assert!(joined.contains("Model installed"), "{joined}");
        assert!(joined.contains("PASS"), "{joined}");
        assert!(joined.contains("Best observed generation"), "{joined}");
        assert!(joined.contains("10.87 tok/s"), "{joined}");
        assert!(joined.contains("~15 GiB"), "{joined}");
        assert!(joined.contains("edit ~/.wslconfig"), "{joined}");
    }

    #[test]
    fn markdown_text_removes_common_raw_markers() {
        let input =
            "## Bottom Line\n\n**10.87 tok/s** and `inline` code\n\n```rust\nfn main() {}\n```";
        let text = markdown_text(input, Style::default(), 120);
        let joined = flatten_lines(&text).join("\n");
        assert!(joined.contains("Bottom Line"), "{joined}");
        assert!(joined.contains("10.87 tok/s"), "{joined}");
        assert!(joined.contains("inline"), "{joined}");
        assert!(joined.contains("fn main()"), "{joined}");
        assert!(!joined.contains("##"), "{joined}");
        assert!(!joined.contains("**"), "{joined}");
        assert!(!joined.contains("```"), "{joined}");
    }

    #[test]
    fn phase_info_renders_friendly_status_without_internal_label() {
        let text = line_to_text(
            &Line_::Info("[phase:synthesize] preparing final response".to_string()),
            80,
        );
        let joined = flatten_lines(&text).join("\n");
        assert!(
            joined.contains("Final response: preparing final response"),
            "{joined}"
        );
        assert!(!joined.contains("phase:"), "{joined}");
    }

    #[test]
    fn phase_info_capitalizes_probe_label() {
        let text = line_to_text(
            &Line_::Info("[phase:probe] validate one representative source item".to_string()),
            80,
        );
        let lines = flatten_lines(&text);
        assert_eq!(
            lines,
            vec!["Probe: validate one representative source item".to_string()]
        );
    }

    #[test]
    fn objective_info_renders_actual_objective() {
        let text = line_to_text(
            &Line_::Info("[objective: fix status bar | checkpoints: branch visible]".to_string()),
            100,
        );
        let lines = flatten_lines(&text);
        assert_eq!(
            lines,
            vec![
                "Objective: fix status bar".to_string(),
                "Checkpoints: branch visible".to_string()
            ]
        );
    }

    #[test]
    fn draw_empty_composer_is_compact_and_clears_debug_artifacts() {
        let mut state = TuiState::new(
            "gpt-5.4".to_string(),
            model_context_window("gpt-5.4"),
            "/home/fixture-user/Documents/Projects/Dext".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.last_turn_context_tokens = 80_000;
        let lines = draw_to_lines(120, 24, &mut state);
        let joined = lines.join("\n");
        assert!(!joined.contains("+12 chars"), "{joined}");
        assert!(joined.contains("Type a request…"), "{joined}");
        assert!(joined.contains("Ctx ["), "{joined}");
        assert!(
            compute_layout(Rect::new(0, 0, 120, 24), &state)
                .input_area
                .height
                <= 3
        );
    }

    #[test]
    fn empty_composer_shows_full_placeholder_at_eighty_columns() {
        let mut state = TuiState::new(
            "gpt-5.4".to_string(),
            model_context_window("gpt-5.4"),
            "/home/fixture-user/Documents/Projects/Dext".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let lines = draw_to_lines(80, 24, &mut state);
        let joined = lines.join("\n");
        assert!(joined.contains("Type a request…"), "{joined}");
    }

    #[test]
    fn transcript_width_uses_available_terminal_space() {
        assert_eq!(transcript_render_width(80), 79);
        assert_eq!(transcript_render_width(160), 159);
        let rect = transcript_content_rect(Rect::new(0, 0, 160, 20));
        assert_eq!(rect.width, 160);
        assert_eq!(rect.x, 0);
    }

    #[test]
    fn wide_layout_only_splits_when_inspector_is_visible() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let wide = Rect::new(0, 0, 180, 32);
        let normal = compute_layout(wide, &state);
        assert_eq!(normal.inspector_area.width, 0);
        assert_eq!(normal.transcript_area.width, 180);

        state.show_inspector = true;
        let inspected = compute_layout(wide, &state);
        assert!(inspected.inspector_area.width >= 34, "{inspected:?}");
        assert_eq!(
            inspected.transcript_area.width + inspected.inspector_area.width,
            180
        );
    }

    #[test]
    fn ansi_and_wide_text_width_are_display_safe() {
        assert_eq!(text_width("\u{1b}[31mPASS\u{1b}[0m"), 4);
        assert_eq!(text_width("界"), 2);
        assert_eq!(text_width("✓"), 1);
    }

    #[test]
    fn clean_table_status_cell_normalizes_status_signals_safely() {
        assert_eq!(clean_table_status_cell("✅ Yes"), "PASS");
        assert_eq!(clean_table_status_cell("✓ No"), "FAIL");
        assert_eq!(clean_table_status_cell("❌ Yes"), "FAIL");
        assert_eq!(clean_table_status_cell("✅ No"), "FAIL");
    }

    #[test]
    fn empty_input_panel_defaults_to_three_rows() {
        let state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        assert_eq!(input_panel_height(&state, 24, 80), 3);
    }

    #[test]
    fn status_details_are_expanded_by_ctrl_t() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );
        assert!(state.show_status_details);
        assert_eq!(
            compute_layout(Rect::new(0, 0, 80, 20), &state)
                .status_area
                .height,
            2
        );
    }

    #[test]
    fn inspector_is_toggled_by_ctrl_i_and_renders_debug_events() {
        let mut state = TuiState::new(
            "test-model".to_string(),
            model_context_window("test-model"),
            ".".to_string(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        state.apply_event(AgentEvent::Info(
            "[phase:synthesize] preparing final response".to_string(),
        ));
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let (steering_tx, _steering_rx) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = Arc::new(AtomicBool::new(false));
        let (runtime_control_tx, _runtime_control_rx) = tokio::sync::mpsc::unbounded_channel();
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('i'), KeyModifiers::CONTROL),
            &tx,
            &runtime_control_tx,
            &steering_tx,
            &interrupt,
        );
        assert!(state.show_inspector);
        let lines = draw_to_lines(160, 28, &mut state);
        let joined = lines.join("\n");
        assert!(joined.contains("inspector"), "{joined}");
        assert!(joined.contains("Debug events"), "{joined}");
        assert!(joined.contains("phase:synthesize"), "{joined}");
    }

    #[test]
    fn clamp_chars_with_indicator_omits_debug_count() {
        let clipped = clamp_chars_with_hint("abcdefghijklmnopqrstuvwxyz", 20);
        assert_eq!(clipped, "abcdefghijklmnopqrs…");
        assert!(!clipped.contains("chars"), "{clipped}");
        assert!(unicode_width::UnicodeWidthStr::width(clipped.as_str()) <= 20);
    }

    #[test]
    fn table_wrap_cell_respects_width() {
        assert_eq!(table_wrap_cell("hello world", 5), vec!["hello", "world"]);
        assert_eq!(table_wrap_cell("hi", 5), vec!["hi"]);
        assert_eq!(table_wrap_cell("", 5), vec![""]);
    }

    #[test]
    fn markdown_alignment_applies_right_and_center_cells() {
        let alignments =
            parse_md_separator_alignments("| --- | :---: | ---: |").expect("separator row");
        assert_eq!(alignments[0], TableColumnAlignment::Left);
        assert_eq!(alignments[1], TableColumnAlignment::Center);
        assert_eq!(alignments[2], TableColumnAlignment::Right);

        let input = "| L | C | R |\n| --- | :---: | ---: |\n| a | b | 7 |";
        let text = markdown_text(input, Style::default(), 120);
        let flat = flatten_lines(&text);
        let joined = flat.join("\n");
        assert!(joined.contains("7"));
    }

    #[test]
    fn generic_slash_lines_use_faded_info_presentation() {
        let text = line_to_text(&Line_::Info("thinking effort: high".to_string()), 80);
        assert_eq!(flatten_lines(&text), vec!["• thinking effort: high"]);
        let style = span_style_for(&text, "thinking effort: high").expect("info style");
        assert_eq!(style.fg, Some(Color::DarkGray));
        assert!(style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn slash_lines_keep_structured_layout_without_ansi_or_info_bullets() {
        let plain = line_to_text(
            &Line_::Slash("Heading\n  /help   show help".to_string()),
            80,
        );
        assert_eq!(
            flatten_lines(&plain),
            vec!["Heading", "  /help   show help"]
        );

        let styled = line_to_text(
            &Line_::Slash("\x1b[1mHeading\x1b[0m\n  /help   show help".to_string()),
            80,
        );
        assert_eq!(
            flatten_lines(&styled),
            vec!["Heading", "  /help   show help"]
        );
        assert!(
            span_style_for(&styled, "Heading")
                .is_some_and(|style| style.add_modifier.contains(Modifier::BOLD))
        );
    }

    #[test]
    fn ansi_info_lines_strip_escape_codes_without_reemitting_raw_escapes() {
        let text = line_to_text(&Line_::Info("\x1b[1mBold\x1b[0m plain".to_string()), 80);
        let flat = flatten_lines(&text);
        assert_eq!(flat, vec!["Bold plain"]);
        assert!(!flat.join("\n").contains('\x1b'));
    }

    #[test]
    fn non_csi_escape_in_info_line_is_sanitized_with_normal_info_style() {
        let text = line_to_text(&Line_::Info("hello \x1bworld".to_string()), 80);
        let flat = flatten_lines(&text);
        assert_eq!(flat, vec!["• hello world"]);
        assert!(!flat.join("\n").contains('\x1b'));
    }

    #[test]
    fn wrap_input_visual_counts_emoji_presentation_as_two_cells() {
        // ⚠️ = U+26A0 (width 1) + U+FE0F (VS16, width 0).
        // Per-char unicode-width counts ⚠ as 1, but terminals render ⚠️ as 2.
        // The wrapper must account for this so tool-call borders don't overflow.
        let text = "ab⚠️cd";
        let (lines, _, _) = wrap_input_visual(text, text.len(), 4);
        // "ab" = 2 cells, "⚠️" = 2 cells → total 4, fits on line 0.
        // "cd" = 2 cells → line 1.
        assert_eq!(lines.len(), 2, "⚠️ should count as 2 cells: {lines:?}");
        assert_eq!(lines[0], "ab⚠️");
        assert_eq!(lines[1], "cd");
    }

    #[test]
    fn wrap_input_visual_keeps_vs16_with_base_char() {
        // The VS16 must stay on the same line as its base char, not wrap separately.
        let text = "aaa⚠️bbb";
        let (lines, _, _) = wrap_input_visual(text, text.len(), 5);
        // "aaa" = 3, "⚠️" = 2 → total 5, fits. "bbb" = 3 → next line.
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].ends_with("⚠️"),
            "VS16 must stay with base: {lines:?}"
        );
    }

    #[test]
    fn wrap_input_visual_vs16_at_exact_boundary() {
        // Emoji at the very end of the line width — should not overflow.
        let text = "abcd⚠️ef";
        let (lines, _, _) = wrap_input_visual(text, text.len(), 6);
        // "abcd" = 4, "⚠️" = 2 → total 6, exactly fits. "ef" → next line.
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert_eq!(lines[0], "abcd⚠️");
        assert_eq!(lines[1], "ef");
    }

    #[test]
    fn wrap_input_visual_places_cursor_after_newline_and_soft_wrap() {
        let (lines, row, col) = wrap_input_visual("hello\n", 6, 20);
        assert_eq!(lines, vec!["hello", ""]);
        assert_eq!((row, col), (1, 0));

        let (_, row, col) = wrap_input_visual("hello\nworld", 5, 20);
        assert_eq!((row, col), (0, 5));

        let (_, row, col) = wrap_input_visual("hello\nworld", 6, 20);
        assert_eq!((row, col), (1, 0));

        let (lines, row, col) = wrap_input_visual("abcdefghijX", 11, 10);
        assert_eq!(lines, vec!["abcdefghij", "X"]);
        assert_eq!((row, col), (1, 1));

        let (_, row, col) = wrap_input_visual("abcdefghijX", 10, 10);
        assert_eq!((row, col), (1, 0));
    }

    #[test]
    fn stream_burst_paces_only_deltas_and_flushes_before_completion() {
        let mut state = TuiState::new(
            "test-model".into(),
            model_context_window("test-model"),
            ".".into(),
            ApprovalProfile::Ask,
            ThinkingEffort::Medium,
        );
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let mut sink = TuiSink {
            tx,
            live_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        };
        let live = sink.live_output_sender().unwrap();
        let mut burst = StreamBurst::default();
        let start = tokio::time::Instant::now();
        let tool_delta = |text: &str| AgentEvent::ToolOutputDelta {
            call_id: "job".into(),
            name: "bash".into(),
            stream: "stdout".into(),
            text: text.into(),
        };
        sink.emit(AgentEvent::ToolCallStart {
            call_id: "job".into(),
            name: "bash".into(),
            summary: "run job".into(),
        });
        live(tool_delta("first "));
        sink.emit(AgentEvent::ThinkingDelta("thinking".into()));
        live(tool_delta("second\n"));
        sink.emit(AgentEvent::TextDelta("answer".into()));
        sink.emit(AgentEvent::ToolCallResult {
            call_id: "job".into(),
            name: "bash".into(),
            ok: true,
            preview: "done".into(),
            content: "done".into(),
        });
        assert!(burst.receive(&mut state, rx.try_recv().unwrap(), start));
        for i in 0..4 {
            assert!(!burst.receive(
                &mut state,
                rx.try_recv().unwrap(),
                start + Duration::from_millis(i)
            ));
            assert_eq!(burst.deadline, Some(start + STREAM_BURST_INTERVAL));
        }
        assert!(state.streaming_text.is_empty());
        assert!(burst.receive(
            &mut state,
            rx.try_recv().unwrap(),
            start + Duration::from_millis(5)
        ));
        let output = state.backend_outputs.back().unwrap();
        assert!(output.text.contains("first second"));
        assert!(!output.running);
        assert!(burst.deadline.is_none());
        assert!(!burst.receive(
            &mut state,
            ToTui::Event(AgentEvent::TextDelta("a".into())),
            start
        ));
        assert!(burst.receive(
            &mut state,
            ToTui::Event(AgentEvent::TextDelta("b".into())),
            start + STREAM_BURST_INTERVAL
        ));
        assert!(state.streaming_text.ends_with("ab"));
    }
}
