#![cfg(unix)]

use std::ffi::OsString;
use std::fs;
use std::fs::File;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TUI_COLS: u16 = 120;
const TUI_ROWS: u16 = 40;
const TUI_NARROW_COLS: u16 = 80;
const TUI_NARROW_ROWS: u16 = 24;
const TUI_WIDE_COLS: u16 = 180;
const TUI_WIDE_ROWS: u16 = 40;

#[test]
fn tui_smoke_launches_real_binary_in_pty() {
    run_tui_smoke(TUI_COLS, TUI_ROWS, true);
}

#[test]
fn tui_smoke_launches_narrow_and_wide_terminals() {
    run_tui_smoke(TUI_NARROW_COLS, TUI_NARROW_ROWS, false);
    run_tui_smoke(TUI_WIDE_COLS, TUI_WIDE_ROWS, false);
}

#[test]
fn tui_checkpoint_warnings_stay_in_transcript_and_preserve_draft() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new("dext-tui-checkpoint-warnings").expect("temp dir");
    let sandbox = temp.path().join("sandbox");
    let dext_home = temp.path().join("dext-home");
    let home = temp.path().join("home");
    for path in [&sandbox, &dext_home, &home] {
        fs::create_dir_all(path).expect("fixture directory");
    }
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&sandbox)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("fixture git");
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "test@example.invalid"],
        vec!["config", "user.name", "Test"],
        vec!["commit", "--allow-empty", "-q", "-m", "base"],
    ] {
        git(&args);
    }
    let head = git(&["rev-parse", "HEAD"]);
    let listener = TcpListener::bind("127.0.0.1:0").expect("mock server");
    listener.set_nonblocking(true).unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut completed = 0;
        while completed < 2 && Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("mock accept: {error}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .expect("bound mock response writes");
            let request = read_mock_openai_request(&mut stream);
            if !String::from_utf8_lossy(&request).starts_with("POST /v1/chat/completions ") {
                stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
                continue;
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            let frame = if completed == 0 {
                let ready = serde_json::json!({"choices":[{"delta":{"reasoning_content":"Checkpoint fixture ready\n"},"finish_reason":null}]});
                write!(stream, "data: {ready}\n\n").unwrap();
                stream.flush().unwrap();
                release_rx
                    .recv_timeout(Duration::from_secs(10))
                    .expect("release tool call");
                serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"checkpoint-write","type":"function","function":{"name":"write_file","arguments":"{\"path\":\"result.txt\",\"content\":\"saved\\n\"}"}}]},"finish_reason":"tool_calls"}]})
            } else {
                serde_json::json!({"choices":[{"delta":{"content":"Checkpoint warning fixture completed successfully."},"finish_reason":"stop"}]})
            };
            write!(stream, "data: {frame}\n\ndata: [DONE]\n\n").unwrap();
            stream.flush().unwrap();
            completed += 1;
        }
        assert_eq!(completed, 2, "mock tool round did not finish");
    });
    let mut pty = Pty::open(TUI_COLS, TUI_ROWS).expect("pty");
    let mut child = spawn_dext_with_env(
        &pty,
        &sandbox,
        &dext_home,
        &home,
        &[
            ("DEXT_PROVIDER", "local"),
            ("DEXT_BASE_URL", &base_url),
            ("DEXT_MODEL", "mock-model"),
            ("DEXT_MODEL_FORCE", "1"),
            ("DEXT_APPROVAL", "always"),
        ],
    )
    .expect("spawn dext");
    assert_visible(
        &mut pty,
        &mut child,
        "Type a request",
        Duration::from_secs(5),
    );

    let checkpoints = sandbox.join(".dext/checkpoints");
    fs::create_dir_all(&checkpoints).unwrap();
    fs::set_permissions(&checkpoints, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        checkpoints.join("manifest.txt"),
        format!("retired-warning-fixture\trefs/dext/checkpoints/fixture/retired-warning-fixture\t{head}\tbash\t1\t{head}\tfalse\t\n"),
    ).unwrap();
    fs::set_permissions(
        checkpoints.join("manifest.txt"),
        fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    let orphan = checkpoints.join(".manifest.txt.tmp-123-456");
    fs::write(&orphan, "orphaned swap").unwrap();
    pty.write_all_retry(b"Save result.txt\r").unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "Checkpoint fixture ready",
        Duration::from_secs(5),
    );
    let draft_start = pty.capture.len();
    pty.write_all_retry(b"\x1b[200~/compact 17\x1b[201~")
        .unwrap();
    assert_visible_since(
        &mut pty,
        &mut child,
        draft_start,
        "/compact 17",
        Duration::from_secs(5),
    );
    let warning_start = pty.capture.len();
    release_tx.send(()).unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "fixture completed successfully",
        Duration::from_secs(10),
    );
    assert_visible_since(
        &mut pty,
        &mut child,
        warning_start,
        "1 tool",
        Duration::from_secs(5),
    );
    let output = strip_ansi(&String::from_utf8_lossy(&pty.capture[warning_start..]));
    assert!(
        output.contains("⚠ [checkpoint] repaired checkpoint manifest mode"),
        "{output}"
    );
    assert!(
        output.contains("⚠ [checkpoint] skipped 1 unreadable manifest entry"),
        "{output}"
    );
    assert!(
        output.contains("⚠ [checkpoint] retention warning:"),
        "{output}"
    );
    assert_eq!(
        fs::read_to_string(sandbox.join("result.txt")).unwrap(),
        "saved\n"
    );
    assert!(
        orphan.exists(),
        "routing must not delete unexpected checkpoint artifacts"
    );

    let replay_start = pty.capture.len();
    pty.resize(&child, TUI_NARROW_COLS, TUI_ROWS).unwrap();
    assert_visible_since(
        &mut pty,
        &mut child,
        replay_start,
        "retention warning",
        Duration::from_secs(5),
    );
    assert_visible_since(
        &mut pty,
        &mut child,
        replay_start,
        "skipped 1 unreadable manifest entry",
        Duration::from_secs(5),
    );
    assert_visible_since(
        &mut pty,
        &mut child,
        replay_start,
        "/compact 17",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"%\r").unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "compact threshold set to 17%",
        Duration::from_secs(5),
    );
    let hooks_start = pty.capture.len();
    fs::write(sandbox.join("hooks.json"), "{ malformed").unwrap();
    pty.write_all_retry(b"/hooks reload\r").unwrap();
    assert_visible_since(
        &mut pty,
        &mut child,
        hooks_start,
        "hooks reloaded",
        Duration::from_secs(5),
    );
    let hook_output = strip_ansi(&String::from_utf8_lossy(&pty.capture[hooks_start..]));
    assert!(
        hook_output.contains("⚠ [hooks] parse error in"),
        "{hook_output}"
    );
    pty.write_all_retry(b"\x04").unwrap();
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(5), &mut pty)
            .unwrap()
            .success()
    );
    assert_no_crash_text(&pty.visible_text());
    server.join().expect("mock server thread");
}

#[test]
fn tui_virtual_workspace_verification_preserves_the_live_composer() {
    let temp = TempDir::new("dext-tui-virtual-workspace").expect("temp dir");
    let sandbox = temp.path().join("sandbox");
    let dext_home = temp.path().join("dext-home");
    let home = temp.path().join("home");
    for path in [&sandbox, &dext_home, &home] {
        fs::create_dir_all(path).unwrap();
    }
    fs::write(sandbox.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    let git = |args: &[&str]| {
        let output = Command::new("git")
            .args(args)
            .current_dir(&sandbox)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("fixture git");
        assert!(output.status.success(), "{output:?}");
    };
    git(&["init", "-q"]);
    git(&["add", "Cargo.toml"]);
    git(&[
        "-c",
        "user.email=test@example.invalid",
        "-c",
        "user.name=Test",
        "commit",
        "-qm",
        "base",
    ]);

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    listener.set_nonblocking(true).unwrap();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut completed = 0;
        while completed < 2 && Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(connection) => connection,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("mock accept: {error}"),
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_write_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let request = read_mock_openai_request(&mut stream);
            let request = String::from_utf8_lossy(&request);
            if !request.starts_with("POST /v1/chat/completions ") {
                stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
                continue;
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            let frame = if completed == 0 {
                let ready = serde_json::json!({"choices":[{"delta":{"reasoning_content":"Workspace fixture ready\n"},"finish_reason":null}]});
                write!(stream, "data: {ready}\n\n").unwrap();
                stream.flush().unwrap();
                release_rx.recv_timeout(Duration::from_secs(10)).unwrap();
                let arguments =
                    serde_json::json!({"command":"cargo test --workspace --quiet"}).to_string();
                serde_json::json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"workspace-test","type":"function","function":{"name":"bash","arguments":arguments}}]},"finish_reason":"tool_calls"}]})
            } else {
                assert!(request.contains("permission denied by user"), "{request}");
                serde_json::json!({"choices":[{"delta":{"content":"Workspace verification round returned: the Cargo test was not run because approval was denied."},"finish_reason":"stop"}]})
            };
            write!(stream, "data: {frame}\n\ndata: [DONE]\n\n").unwrap();
            stream.flush().unwrap();
            completed += 1;
        }
        assert_eq!(completed, 2, "mock tool round did not finish");
    });

    // Without approval, the fingerprint preflight still runs, but Cargo does not.
    let mut pty = Pty::open(TUI_COLS, TUI_ROWS).unwrap();
    let mut child = spawn_dext_with_env(
        &pty,
        &sandbox,
        &dext_home,
        &home,
        &[("DEXT_BASE_URL", &base_url)],
    )
    .unwrap();
    let timeout = Duration::from_secs(5);
    assert_visible(&mut pty, &mut child, "Type a request", timeout);
    pty.write_all_retry(b"Check this workspace\r").unwrap();
    assert_visible(&mut pty, &mut child, "Workspace fixture ready", timeout);
    let draft_start = pty.capture.len();
    pty.write_all_retry(b"\x1b[200~/compact 17\x1b[201~")
        .unwrap();
    assert_visible_since(&mut pty, &mut child, draft_start, "/compact 17", timeout);
    release_tx.send(()).unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "Workspace verification round returned",
        timeout,
    );
    // Wait for the turn-end summary before submitting a non-runtime slash command.
    assert_visible(&mut pty, &mut child, "1 tool ·", timeout);
    assert_eq!(
        count_bytes(&pty.capture, b"\x1b[?2004l"),
        0,
        "terminal restored mid-session"
    );

    pty.write_all_retry(b"%\r").unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "compact threshold set to 17%",
        timeout,
    );
    pty.write_all_retry(b"\x04").unwrap();
    assert!(
        wait_for_exit(&mut child, timeout, &mut pty)
            .unwrap()
            .success()
    );
    assert_no_crash_text(&pty.visible_text());
    assert!(!dext_home.join("crashes").exists());
    server.join().unwrap();
}

#[test]
fn tui_signals_clear_the_inline_viewport_before_reporting_shutdown() {
    for (signal, name) in [
        (libc::SIGTERM, "SIGTERM"),
        (libc::SIGINT, "SIGINT"),
        (libc::SIGHUP, "SIGHUP"),
    ] {
        check_tui_signal_shutdown(signal, name);
    }
}

fn check_tui_signal_shutdown(signal: libc::c_int, name: &str) {
    let temp = TempDir::new("dext-tui-signal").unwrap();
    let sandbox = temp.path().join("sandbox");
    let dext_home = temp.path().join("dext-home");
    let home = temp.path().join("home");
    for path in [&sandbox, &dext_home, &home] {
        fs::create_dir_all(path).unwrap();
    }
    let mut pty = Pty::open(TUI_COLS, TUI_ROWS).unwrap();
    let mut child = spawn_dext(&pty, &sandbox, &dext_home, &home).unwrap();
    let timeout = Duration::from_secs(5);
    assert_visible(&mut pty, &mut child, "Type a request", timeout);
    // A bracketed paste renders in one input event instead of per-key deltas.
    pty.write_all_retry(b"\x1b[200~unsent draft\x1b[201~")
        .unwrap();
    assert_visible(&mut pty, &mut child, "unsent draft", timeout);

    let offset = pty.capture.len();
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, signal) }, 0);
    let status = wait_for_exit(&mut child, timeout, &mut pty).unwrap();
    let output = String::from_utf8_lossy(&pty.capture[offset..]);
    assert_eq!(status.code(), Some(128 + signal), "{output:?}");
    let clear = output
        .find("\x1b[J")
        .or_else(|| output.find("\x1b[0J"))
        .expect("clear the inline viewport");
    let reset = output.find("\x1b[?2004l").expect("restore bracketed paste");
    let notice = output
        .find(&format!("Dext stopped after {name}"))
        .expect("signal notice");
    assert!(clear < reset && reset < notice, "{output:?}");
    assert!(
        !output.contains("\x1b[3J"),
        "shutdown must not purge scrollback"
    );
    assert_no_crash_text(&output);
    assert!(!dext_home.join("crashes").exists());
}

#[test]
fn tui_resize_keeps_inline_session_responsive_and_dsr_bounded() {
    let temp = TempDir::new("dext-tui-resize").expect("temp dir");
    let sandbox = temp.path().join("sandbox");
    let dext_home = temp.path().join("dext-home");
    let home = temp.path().join("home");
    fs::create_dir_all(&sandbox).expect("sandbox");
    fs::create_dir_all(&dext_home).expect("dext home");
    fs::create_dir_all(&home).expect("home");

    let (mock_base_url, release_stream, mock_server) = spawn_slow_openai_server();
    let mut pty = Pty::open(TUI_COLS, TUI_ROWS).expect("open pty");
    let mut child = spawn_dext_with_env(
        &pty,
        &sandbox,
        &dext_home,
        &home,
        &[
            ("DEXT_PROVIDER", "local"),
            ("DEXT_BASE_URL", mock_base_url.as_str()),
            ("DEXT_MODEL", "mock-model"),
            ("DEXT_MODEL_FORCE", "1"),
        ],
    )
    .expect("spawn dext in pty");
    assert_visible(&mut pty, &mut child, "◆ Dext  v", Duration::from_secs(5));

    const TRANSCRIPT_BLOCKS: usize = 24;
    // Each submitted command contributes a separator, a three-row user card,
    // and one rendered slash-result row. The streaming prompt contributes the
    // same separator/card rows before the resize begins.
    const ROWS_PER_SUBMITTED_COMMAND: usize = 5;
    const STREAMING_PROMPT_ROWS: usize = 8;
    const BANNER_ROW_BUDGET: usize = 12;
    for expected in 1..=TRANSCRIPT_BLOCKS {
        let command = format!("/compact {expected}%\r");
        let output = format!("compact threshold set to {expected}%");
        pty.write_all_retry(command.as_bytes())
            .expect("send fixture command");
        let found = pty
            .wait_for(&mut child, &output, Duration::from_secs(5))
            .expect("wait for fixture output");
        assert!(
            found,
            "fixture block {expected} did not render; visible tail:\n{}",
            tail(&pty.visible_text(), 3000)
        );
    }

    pty.write_all_retry(b"Answer exactly: streaming-first streaming-last\r")
        .expect("start streaming fixture");
    assert_visible(
        &mut pty,
        &mut child,
        "thinking-stream-first",
        Duration::from_secs(5),
    );
    assert_visible(
        &mut pty,
        &mut child,
        "streaming-first",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"/compact 7")
        .expect("type while stream is live");

    pty.pump_for(&mut child, Duration::from_millis(160))
        .expect("settle populated transcript");
    let before_resize = pty.terminal_io_counts();
    let before_resize_capture = pty.capture.len();

    let resize_burst = [
        (100, 32),
        (92, 30),
        (84, 27),
        (TUI_NARROW_COLS, TUI_NARROW_ROWS),
    ];
    for (index, (cols, rows)) in resize_burst.into_iter().enumerate() {
        pty.resize(&child, cols, rows).expect("resize burst step");
        if index == 1 {
            pty.write_all_retry(b"%")
                .expect("continue typing during resize burst");
        }
        pty.pump_for(&mut child, Duration::from_millis(25))
            .expect("pump resize burst step");
    }
    pty.pump_for(&mut child, Duration::from_millis(500))
        .expect("settle narrow resize burst");
    // Slow hosts can complete an intermediate-width replay first; measuring the wide
    // resize before the final narrow replay closes would split that transaction.
    assert_resize_replay_settled_at(
        &mut pty,
        &mut child,
        before_resize_capture,
        TUI_NARROW_COLS,
        Duration::from_secs(10),
    );
    let narrow_resize = pty.terminal_io_counts() - before_resize;
    eprintln!("narrow resize terminal I/O: {narrow_resize:?}");
    assert!(
        narrow_resize.dsr_queries <= resize_burst.len().saturating_add(1),
        "resize burst issued more than one cursor query per OS resize: {narrow_resize:?}"
    );
    assert!(
        narrow_resize.clear_all > 0 && narrow_resize.clear_all <= resize_burst.len(),
        "resize burst must rebuild at least once and at most once per effective width: {narrow_resize:?}"
    );
    assert_eq!(
        narrow_resize.purge_scrollback, narrow_resize.clear_all,
        "every full replay must pair one scrollback purge with one display clear: {narrow_resize:?}"
    );
    assert_resize_resets_clear_before_purge_and_replay_one_banner(
        &pty.capture[before_resize_capture..],
        narrow_resize.clear_all,
    );
    let rendered_row_budget = TRANSCRIPT_BLOCKS
        .saturating_mul(ROWS_PER_SUBMITTED_COMMAND)
        .saturating_add(STREAMING_PROMPT_ROWS)
        .saturating_add(BANNER_ROW_BUDGET);
    let narrow_clear_bound = resize_clear_after_bound(
        rendered_row_budget,
        resize_burst.len(),
        usize::from(TUI_NARROW_ROWS),
        resize_burst.len(),
    );
    let narrow_replay_clears =
        resize_replay_clear_after_count(&pty.capture[before_resize_capture..]);
    assert!(
        narrow_replay_clears <= narrow_clear_bound,
        "narrow replay clears {narrow_replay_clears} exceeded the terminal-height chunk bound ({narrow_clear_bound}): {narrow_resize:?}"
    );

    let before_wide = pty.terminal_io_counts();
    let before_wide_capture = pty.capture.len();
    pty.resize(&child, TUI_WIDE_COLS, TUI_WIDE_ROWS)
        .expect("resize wide");
    let wide_rebuilt = pty
        .wait_for_clear_all(
            &mut child,
            before_wide.clear_all.saturating_add(1),
            Duration::from_secs(3),
        )
        .expect("wait for wide resize replay");
    assert!(
        wide_rebuilt,
        "wide resize replay did not start within the bounded wait: {:?}",
        pty.terminal_io_counts() - before_wide
    );
    assert_resize_replay_settled_at(
        &mut pty,
        &mut child,
        before_wide_capture,
        TUI_WIDE_COLS,
        Duration::from_secs(10),
    );
    pty.pump_for(&mut child, Duration::from_millis(200))
        .expect("observe settled wide resize");
    let wide_resize = pty.terminal_io_counts() - before_wide;
    eprintln!("wide resize terminal I/O: {wide_resize:?}");
    assert!(
        wide_resize.dsr_queries <= 3,
        "wide resize issued transcript-proportional cursor queries: {wide_resize:?}"
    );
    assert_eq!(
        wide_resize.clear_all, 1,
        "one effective wide resize must clear the visible display once before full replay: {wide_resize:?}"
    );
    assert_eq!(
        wide_resize.purge_scrollback, wide_resize.clear_all,
        "the wide replay must pair its scrollback purge and display clear: {wide_resize:?}"
    );
    assert_resize_resets_clear_before_purge_and_replay_one_banner(
        &pty.capture[before_wide_capture..],
        wide_resize.clear_all,
    );
    let wide_clear_bound =
        resize_clear_after_bound(rendered_row_budget, 1, usize::from(TUI_WIDE_ROWS), 1);
    let wide_replay_clears = resize_replay_clear_after_count(&pty.capture[before_wide_capture..]);
    assert!(
        wide_replay_clears <= wide_clear_bound,
        "wide replay clears {wide_replay_clears} exceeded the terminal-height chunk bound ({wide_clear_bound}): {wide_resize:?}"
    );

    assert!(
        child.try_wait().expect("query child status").is_none(),
        "TUI exited during resize; visible tail:\n{}",
        tail(&pty.visible_text(), 3000)
    );
    release_stream.send(()).expect("release mock stream");
    assert_visible(
        &mut pty,
        &mut child,
        "streaming-final",
        Duration::from_secs(10),
    );
    assert_visible(
        &mut pty,
        &mut child,
        "thinking-stream-last",
        Duration::from_secs(10),
    );
    pty.pump_for(&mut child, Duration::from_millis(800))
        .expect("settle completed streaming turn");
    pty.write_all_retry(b"\r")
        .expect("submit input assembled during resize");
    assert_visible(
        &mut pty,
        &mut child,
        "compact threshold set to 7%",
        Duration::from_secs(3),
    );
    assert!(
        child.try_wait().expect("query child status").is_none(),
        "TUI exited during resize; visible tail:\n{}",
        tail(&pty.visible_text(), 3000)
    );

    pty.write_all_retry(b"\x04").expect("send raw Ctrl+D");
    let status =
        wait_for_exit(&mut child, Duration::from_secs(5), &mut pty).expect("wait for dext exit");
    assert!(
        status.success(),
        "visible tail:\n{}",
        tail(&pty.visible_text(), 3000)
    );
    assert_no_crash_text(&pty.visible_text());
    mock_server.join().expect("mock server thread");
}

#[test]
fn tui_streams_mermaid_and_prose_into_history_before_provider_completion() {
    let temp = TempDir::new("dext-tui-answer-history").expect("temp dir");
    let sandbox = temp.path().join("sandbox");
    let dext_home = temp.path().join("dext-home");
    let home = temp.path().join("home");
    for path in [&sandbox, &dext_home, &home] {
        fs::create_dir_all(path).expect("fixture directory");
    }
    let listener = TcpListener::bind("127.0.0.1:0").expect("mock server");
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        for connection in listener.incoming() {
            let mut stream = connection.expect("mock connection");
            let request = read_mock_openai_request(&mut stream);
            if !String::from_utf8_lossy(&request).starts_with("POST /v1/chat/completions ") {
                stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
                continue;
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            let source = format!(
                "history-before-complete.\n\n```mermaid\nflowchart LR\nA[Request] --> B[(\"Result\")]\n```\n\n```mermaid\nflowchart TD\nSTART[CycleStart] --> DB[(\"CycleStore\")]\nDB --> DONE[CycleDone]\nDONE -.->|retry| START\n```\n\n```mermaid\nflowchart LR\nV[\"view line 0+64\"] -->|\"zoom(0,64)\"| A[\"0+32, 32+32\"]\nA -->|\"zoom(32,32)\"| B[\"32+16, 48+16\"]\nB -->|\"3 more zooms\"| C[\"40+2, 42+2\"]\nC -->|\"zoom(40,2)\"| D[\"40+1, 41+1\"]\nD -->|\"zoom(41,1)\"| E[\"msg 41, whole\"]\n```\n\n{}",
                "Progressive prose remains readable while the response is still being written. "
                    .repeat(14)
            );
            for chunk in source.as_bytes().chunks(43) {
                let text = std::str::from_utf8(chunk).unwrap();
                let frame = format!(
                    "data: {}\n\n",
                    serde_json::json!({"choices":[{"delta":{"content":text},"finish_reason":null}]})
                );
                stream.write_all(frame.as_bytes()).unwrap();
                stream.flush().unwrap();
                std::thread::sleep(Duration::from_millis(12));
            }
            let live_marker = format!(
                "data: {}\n\n",
                serde_json::json!({"choices":[{"delta":{"content":"\n\nlive-tail-before-complete"},"finish_reason":null}]})
            );
            stream.write_all(live_marker.as_bytes()).unwrap();
            stream.flush().unwrap();
            release_rx
                .recv_timeout(Duration::from_secs(40))
                .expect("release delayed stream");
            let frame = format!(
                "data: {}\n\n",
                serde_json::json!({"choices":[{"delta":{"content":"\n\ncompletion-after-release"},"finish_reason":null}]})
            );
            stream.write_all(frame.as_bytes()).unwrap();
            stream.write_all(b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n").unwrap();
            stream.flush().unwrap();
            break;
        }
    });
    let mut pty = Pty::open(240, 40).expect("pty");
    let mut child = spawn_dext_with_env(
        &pty,
        &sandbox,
        &dext_home,
        &home,
        &[
            ("DEXT_PROVIDER", "local"),
            ("DEXT_BASE_URL", &base_url),
            ("DEXT_MODEL", "mock-model"),
            ("DEXT_MODEL_FORCE", "1"),
        ],
    )
    .expect("spawn dext");
    assert_visible(&mut pty, &mut child, "◆ Dext  v", Duration::from_secs(5));
    pty.write_all_retry(b"Show the flow\r").unwrap();
    // macOS PTY redraws can backpressure the small-delta fixture under parallel CI load.
    assert_visible(
        &mut pty,
        &mut child,
        "live-tail-before-complete",
        Duration::from_secs(15),
    );
    pty.pump_for(&mut child, Duration::from_millis(200))
        .unwrap();
    let output = pty.visible_text();
    assert!(output.contains("history-before-complete"), "{output}");
    assert!(
        output.contains("Request") && output.contains("Result") && output.contains('▶'),
        "{output}"
    );
    assert!(
        output.contains("CycleStore") && output.contains("CycleDone"),
        "{output}"
    );
    assert!(output.contains('├') && output.contains('┆'), "{output}");
    assert!(!output.contains("flowchart LR"), "{output}");
    assert!(!output.contains("completion-after-release"));
    assert_eq!(output.matches("┌─ dext").count(), 1, "{output}");
    assert!(
        output.contains("Responding  ·  "),
        "response activity missing above composer: {output}"
    );
    pty.write_all_retry(b"/compact 13").unwrap();
    pty.pump_for(&mut child, Duration::from_millis(200))
        .unwrap();
    let before = pty.terminal_io_counts();
    let narrow_start = pty.capture.len();
    pty.resize(&child, 80, 35).unwrap();
    assert!(
        pty.wait_for_clear_all(&mut child, before.clear_all + 1, Duration::from_secs(3))
            .unwrap()
    );
    // Inline autoresize can repaint the live tail before the history replay; inspect the
    // narrow view only after the replay completes and the live tail is repainted after it.
    assert_resize_replay_complete(&mut pty, &mut child, narrow_start, Duration::from_secs(10));
    let replay_clear = narrow_start
        + byte_offsets(&pty.capture[narrow_start..], b"\x1b[2J")
            .last()
            .copied()
            .expect("narrow replay clear");
    assert_visible_since(
        &mut pty,
        &mut child,
        replay_clear,
        "live-tail-before-complete",
        Duration::from_secs(10),
    );
    let narrow = strip_ansi(&String::from_utf8_lossy(&pty.capture[narrow_start..]));
    assert!(narrow.contains("vertical reflow"), "{narrow}");
    assert!(
        narrow.contains("view line 0+64") && narrow.contains("msg 41, whole"),
        "{narrow}"
    );
    assert_eq!(narrow.matches('▼').count(), 8, "{narrow}");
    assert!(
        narrow.contains("CycleStore") && narrow.contains("CycleStart"),
        "{narrow}"
    );
    assert!(!narrow.contains("Mermaid source"), "{narrow}");
    assert_response_painted_below_activity(
        &pty.capture[narrow_start..],
        "live-tail-before-complete",
    );
    release_tx.send(()).unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "completion-after-release",
        Duration::from_secs(10),
    );
    pty.pump_for(&mut child, Duration::from_millis(300))
        .unwrap();
    pty.write_all_retry(b"%\r").unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "compact threshold set to 13%",
        Duration::from_secs(5),
    );
    let before_wide = pty.terminal_io_counts();
    let wide_start = pty.capture.len();
    pty.resize(&child, 240, 40).unwrap();
    assert!(
        pty.wait_for_clear_all(
            &mut child,
            before_wide.clear_all + 1,
            Duration::from_secs(3)
        )
        .unwrap()
    );
    assert_visible_since(
        &mut pty,
        &mut child,
        wide_start,
        "completion-after-release",
        Duration::from_secs(10),
    );
    assert_resize_replay_complete(&mut pty, &mut child, wide_start, Duration::from_secs(10));
    let wide = strip_ansi(&String::from_utf8_lossy(&pty.capture[wide_start..]));
    assert!(
        wide.contains("view line 0+64") && wide.contains("msg 41, whole"),
        "{wide}"
    );
    assert_eq!(wide.matches('▶').count(), 6, "{wide}");
    assert_eq!(wide.matches('▼').count(), 3, "{wide}");
    assert!(
        wide.contains("CycleStore") && wide.contains("CycleDone"),
        "{wide}"
    );
    assert!(
        !wide.contains("vertical reflow") && !wide.contains("Mermaid source"),
        "{wide}"
    );
    assert_no_crash_text(&pty.visible_text());
    pty.write_all_retry(b"\x04").unwrap();
    let status = wait_for_exit(&mut child, Duration::from_secs(5), &mut pty).unwrap();
    assert!(status.success());
    server.join().unwrap();
}

#[test]
fn tui_thinking_handoff_keeps_answer_card_contiguous_without_completion_repaint() {
    let temp = TempDir::new("dext-tui-thinking-handoff").expect("temp dir");
    let sandbox = temp.path().join("sandbox");
    let dext_home = temp.path().join("dext-home");
    let home = temp.path().join("home");
    for path in [&sandbox, &dext_home, &home] {
        fs::create_dir_all(path).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        for connection in listener.incoming() {
            let mut stream = connection.unwrap();
            let request = read_mock_openai_request(&mut stream);
            if !String::from_utf8_lossy(&request).starts_with("POST /v1/chat/completions ") {
                stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
                continue;
            }
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            let frames = [
                serde_json::json!({"choices":[{"delta":{"reasoning_content":"Considering Git Tree Status\n\npending-thinking-before-answer"},"finish_reason":null}]}),
                serde_json::json!({"choices":[{"delta":{"content":"Committed successfully.\n\n- Included implementation and documentation.\n- Preserved evidence.\n\nanswer-live-marker"},"finish_reason":null}]}),
            ];
            for frame in frames {
                stream
                    .write_all(format!("data: {frame}\n\n").as_bytes())
                    .unwrap();
            }
            stream.flush().unwrap();
            release_rx.recv_timeout(Duration::from_secs(20)).unwrap();
            let frames = [
                serde_json::json!({"choices":[{"delta":{"reasoning_content":"\n\nlate-thinking-after-card\n"},"finish_reason":null}]}),
                serde_json::json!({"choices":[{"delta":{"content":"\n\nanswer-completed-marker"},"finish_reason":null}]}),
                serde_json::json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            ];
            for frame in frames {
                stream
                    .write_all(format!("data: {frame}\n\n").as_bytes())
                    .unwrap();
            }
            stream.write_all(b"data: [DONE]\n\n").unwrap();
            stream.flush().unwrap();
            break;
        }
    });
    let mut pty = Pty::open(100, 35).unwrap();
    let mut child = spawn_dext_with_env(
        &pty,
        &sandbox,
        &dext_home,
        &home,
        &[
            ("DEXT_PROVIDER", "local"),
            ("DEXT_BASE_URL", &base_url),
            ("DEXT_MODEL", "mock-model"),
            ("DEXT_MODEL_FORCE", "1"),
        ],
    )
    .unwrap();
    assert_visible(&mut pty, &mut child, "◆ Dext  v", Duration::from_secs(5));
    pty.write_all_retry(b"Show the status\r").unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "answer-live-marker",
        Duration::from_secs(5),
    );
    pty.pump_for(&mut child, Duration::from_millis(200))
        .unwrap();
    let live = pty.visible_text();
    assert!(
        live.rfind("pending-thinking-before-answer").unwrap() < live.find("┌─ dext").unwrap(),
        "{live}"
    );
    assert!(
        live.contains("Responding  ·  "),
        "response activity missing above composer: {live}"
    );
    pty.write_all_retry(b"/compact 17").unwrap();
    pty.pump_for(&mut child, Duration::from_millis(150))
        .unwrap();
    let before = pty.terminal_io_counts();
    let completion_start = pty.capture.len();
    release_tx.send(()).unwrap();
    assert_visible_since(
        &mut pty,
        &mut child,
        completion_start,
        "late-thinking-after-card",
        Duration::from_secs(5),
    );
    pty.pump_for(&mut child, Duration::from_millis(200))
        .unwrap();
    let completed = strip_ansi(&String::from_utf8_lossy(&pty.capture[completion_start..]));
    assert!(completed.contains("answer-completed-marker"), "{completed}");
    assert!(
        !completed.contains("pending-thinking-before-answer"),
        "{completed}"
    );
    assert!(!completed.contains("┌─ dext"), "{completed}");
    assert!(
        completed.find('└').unwrap() < completed.find("late-thinking-after-card").unwrap(),
        "{completed}"
    );
    let after = pty.terminal_io_counts();
    assert_eq!(after.clear_all, before.clear_all);
    assert_eq!(after.purge_scrollback, before.purge_scrollback);
    pty.write_all_retry(b"%\r").unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "compact threshold set to 17%",
        Duration::from_secs(5),
    );
    let replay_start = pty.capture.len();
    pty.resize(&child, 80, 35).unwrap();
    assert!(
        pty.wait_for_clear_all(&mut child, after.clear_all + 1, Duration::from_secs(3))
            .unwrap()
    );
    assert_visible_since(
        &mut pty,
        &mut child,
        replay_start,
        "compact threshold set to 17%",
        Duration::from_secs(10),
    );
    let replay = strip_ansi(&String::from_utf8_lossy(&pty.capture[replay_start..]));
    let opening = replay
        .find("┌─ dext")
        .unwrap_or_else(|| panic!("missing answer opening:\n{replay}"));
    let closing = opening
        + replay[opening..]
            .find('└')
            .unwrap_or_else(|| panic!("missing answer closing:\n{replay}"));
    assert!(
        replay.find("pending-thinking-before-answer").unwrap() < opening,
        "{replay}"
    );
    assert!(
        replay.find("late-thinking-after-card").unwrap() > closing,
        "{replay}"
    );
    assert_eq!(replay.matches("┌─ dext").count(), 1);
    assert_no_crash_text(&pty.visible_text());
    pty.write_all_retry(b"\x04").unwrap();
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(5), &mut pty)
            .unwrap()
            .success()
    );
    server.join().unwrap();
}

#[test]
fn tui_smoke_shift_enter_inserts_newline() {
    let temp = TempDir::new("dext-tui-shift-enter").expect("temp dir");
    let sandbox = temp.path().join("sandbox");
    let dext_home = temp.path().join("dext-home");
    let home = temp.path().join("home");
    fs::create_dir_all(&sandbox).expect("sandbox");
    fs::create_dir_all(&dext_home).expect("dext home");
    fs::create_dir_all(&home).expect("home");

    let mut pty = Pty::open(TUI_COLS, TUI_ROWS).expect("open pty");
    let mut child = spawn_dext_with_env(
        &pty,
        &sandbox,
        &dext_home,
        &home,
        &[("TERM_PROGRAM", "WezTerm")],
    )
    .expect("spawn dext in pty");

    assert_visible(&mut pty, &mut child, "◆ Dext  v", Duration::from_secs(5));
    pty.write_all_retry(b"hello").expect("send text");
    pty.write_all_retry(b"\x1b[13;2u")
        .expect("send Shift+Enter CSI-u");
    pty.write_all_retry(b"world").expect("send more text");
    assert_visible(&mut pty, &mut child, "hello", Duration::from_secs(2));
    assert_visible(&mut pty, &mut child, "world", Duration::from_secs(2));
    let visible = pty.visible_text();
    assert!(
        visible.contains("│hello") && visible.contains("│     world"),
        "{}",
        tail(&visible, 3000)
    );

    pty.write_all_retry(b"\x1b[100;5u")
        .expect("send Ctrl+D CSI-u");
    let status =
        wait_for_exit(&mut child, Duration::from_secs(5), &mut pty).expect("wait for dext exit");
    assert!(
        status.success(),
        "visible tail:\n{}",
        tail(&pty.visible_text(), 3000)
    );
}

#[test]
fn tui_path_picker_inserts_without_submitting_and_preserves_draft_on_cancel() {
    let temp = TempDir::new("dext-tui-path-picker").expect("temp dir");
    let sandbox = temp.path().join("sandbox");
    let dext_home = temp.path().join("dext-home");
    let home = temp.path().join("home");
    for dir in [&sandbox, &dext_home, &home] {
        fs::create_dir_all(dir).expect("create directory");
    }
    fs::create_dir_all(sandbox.join("src")).expect("create project directory");
    fs::write(sandbox.join("src/hello world.rs"), "fixture").expect("create project file");
    let mut pty = Pty::open(TUI_COLS, TUI_ROWS).expect("open pty");
    let mut child =
        spawn_dext_with_env(&pty, &sandbox, &dext_home, &home, &[]).expect("spawn dext in pty");
    assert_visible(
        &mut pty,
        &mut child,
        "Type a request",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"check ").expect("type draft");
    pty.write_all_retry(b"\x10")
        .expect("open picker with Ctrl+P");
    assert_visible(
        &mut pty,
        &mut child,
        "project paths",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"hwr").expect("filter project paths");
    assert_visible(
        &mut pty,
        &mut child,
        "hello world.rs",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"\r").expect("insert chosen path");
    assert_visible(&mut pty, &mut child, "`src/hello", Duration::from_secs(5));
    assert_visible(&mut pty, &mut child, "world.rs`", Duration::from_secs(5));
    pty.write_all_retry(b"\x10").expect("reopen picker");
    assert_visible(
        &mut pty,
        &mut child,
        "project paths",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"\x1b").expect("cancel picker");
    pty.pump_for(&mut child, Duration::from_millis(150))
        .expect("redraw draft");
    assert!(!pty.visible_text().contains("[error]"));
    pty.write_all_retry(b"\x04")
        .expect("quit without sending draft");
    let status =
        wait_for_exit(&mut child, Duration::from_secs(5), &mut pty).expect("wait for dext exit");
    assert!(
        status.success(),
        "visible tail:\n{}",
        tail(&pty.visible_text(), 3000)
    );
}

#[test]
fn tui_background_preference_is_saved_and_controls_keep_terminal_usable() {
    let temp = TempDir::new("dext-tui-background-preference").unwrap();
    let sandbox = temp.path().join("sandbox");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    let sessions = temp.path().join("sessions");
    for path in [&sandbox, &state, &home, &sessions] {
        fs::create_dir_all(path).unwrap();
    }
    let mut pty = Pty::open(TUI_COLS, TUI_ROWS).unwrap();
    let mut child = spawn_dext_configured(
        &pty,
        &sandbox,
        &state,
        &home,
        &[
            ("DEXT_PROVIDER", "local"),
            ("DEXT_BASE_URL", "http://127.0.0.1:1"),
            ("DEXT_MODEL", "mock-model"),
            ("DEXT_MODEL_FORCE", "1"),
            ("DEXT_SESSIONS_DIR", sessions.to_str().unwrap()),
        ],
        true,
    )
    .unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "Type a request",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"/compact background status\r")
        .unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "background compaction: on",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"/compact background off\r").unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "background compaction: off",
        Duration::from_secs(5),
    );
    let saved = fs::read_dir(&sessions)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("_latest.jsonl"))
        .find(|file| file.is_file())
        .expect("per-session choice saves even empty history");
    let header = || -> serde_json::Value {
        serde_json::from_str(fs::read_to_string(&saved).unwrap().lines().next().unwrap()).unwrap()
    };
    assert_eq!(header()["background_compact"], false);
    let at = pty.capture.len();
    pty.write_all_retry(format!("/resume {}\r", saved.display()).as_bytes())
        .unwrap();
    assert_visible_since(&mut pty, &mut child, at, "loaded", Duration::from_secs(5));
    let at = pty.capture.len();
    pty.write_all_retry(b"/compact background status\r")
        .unwrap();
    assert_visible_since(
        &mut pty,
        &mut child,
        at,
        "background compaction: off",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"/compact background on\r").unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while header()["background_compact"] != true {
        assert!(
            Instant::now() < deadline,
            "re-enabled preference was not saved"
        );
        pty.pump_for(&mut child, Duration::from_millis(30)).unwrap();
    }
    pty.write_all_retry(b"/history\r").unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "history: 0 messages",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"\x04").unwrap();
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(5), &mut pty)
            .unwrap()
            .success()
    );
}

#[test]
fn tui_background_summary_applies_while_idle_and_keeps_input_available() {
    run_tui_background_summary(false);
}

#[test]
fn tui_background_discard_persists_usage_before_shutdown() {
    run_tui_background_summary(true);
}

fn run_tui_background_summary(discard: bool) {
    let temp = TempDir::new("dext-tui-background").unwrap();
    let sandbox = temp.path().join("sandbox");
    let state = temp.path().join("state");
    let home = temp.path().join("home");
    let sessions = temp.path().join("sessions");
    for path in [&sandbox, &state, &home, &sessions] {
        fs::create_dir_all(path).unwrap();
    }
    let mut fixture = format!(
        "{}\n",
        serde_json::json!({"version":4,"model":"mock-model","system":"test","session_id":"background-source","sandbox":sandbox,"compact_threshold_chars":30000})
    );
    for index in 0..12 {
        fixture.push_str(&format!("{}\n", serde_json::json!({"role":if index % 2 == 0 {"user"} else {"assistant"},"content":[{"type":"text","text":"context ".repeat(250)}]})));
    }
    fs::write(sandbox.join("source.jsonl"), fixture).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(20);
        let mut completed = 0;
        let mut summary = None;
        let mut release_rx = Some(release_rx);
        while completed < 2 && Instant::now() < deadline {
            let (mut stream, _) = match listener.accept() {
                Ok(value) => value,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                Err(error) => panic!("background provider: {error}"),
            };
            stream.set_nonblocking(false).unwrap();
            let request = read_mock_openai_request(&mut stream);
            let end = request.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            if request.len() == end {
                stream
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .unwrap();
                continue;
            }
            let value: serde_json::Value = serde_json::from_slice(&request[end..]).unwrap();
            completed += 1;
            if value["stream"] == false {
                let release = release_rx.take().unwrap();
                summary = Some(std::thread::spawn(move || {
                    release.recv_timeout(Duration::from_secs(15)).unwrap();
                    let summary = if discard {
                        "context ".repeat(4000)
                    } else {
                        "background-idle-summary".into()
                    };
                    let body = serde_json::json!({"choices":[{"message":{"content":summary}}],"usage":{"prompt_tokens":11,"completion_tokens":7}}).to_string();
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }));
            } else {
                let body = "data: {\"choices\":[{\"delta\":{\"content\":\"Foreground TUI answer completed while the background summary worker is blocked; input stays usable and ready.\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            }
        }
        assert_eq!(completed, 2);
        summary.unwrap().join().unwrap();
    });
    let mut pty = Pty::open(TUI_COLS, TUI_ROWS).unwrap();
    let mut child = spawn_dext_configured(
        &pty,
        &sandbox,
        &state,
        &home,
        &[
            ("DEXT_PROVIDER", "local"),
            ("DEXT_BASE_URL", &base),
            ("DEXT_MODEL", "mock-model"),
            ("DEXT_MODEL_FORCE", "1"),
            ("DEXT_BACKGROUND_COMPACT", "1"),
            ("DEXT_SESSIONS_DIR", sessions.to_str().unwrap()),
        ],
        true,
    )
    .unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "Type a request",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"/resume source.jsonl\r").unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "loaded 12 messages",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"Hello\r").unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "Foreground TUI answer",
        Duration::from_secs(5),
    );
    pty.pump_for(&mut child, Duration::from_millis(150))
        .unwrap();
    pty.write_all_retry(b"/history\r").unwrap();
    assert_visible(
        &mut pty,
        &mut child,
        "history: 14 messages",
        Duration::from_secs(5),
    );
    let saved = sessions.join("background-source/_latest.jsonl");
    let usage = |file: &Path| -> Option<(u64, u64)> {
        let text = fs::read_to_string(file).ok()?;
        let header: serde_json::Value = serde_json::from_str(text.lines().next()?).ok()?;
        Some((
            header["usage"]["input"].as_u64()?,
            header["usage"]["output"].as_u64()?,
        ))
    };
    let before_usage = usage(&saved).expect("foreground session saved");
    release_tx.send(()).unwrap();
    if !discard {
        assert_visible(
            &mut pty,
            &mut child,
            "background-idle-summary",
            Duration::from_secs(5),
        );
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if usage(&saved) == Some((before_usage.0 + 11, before_usage.1 + 7)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "idle summary usage was not persisted: {:?}",
            usage(&saved)
        );
        pty.pump_for(&mut child, Duration::from_millis(30)).unwrap();
    }
    if discard {
        assert_eq!(fs::read_to_string(&saved).unwrap().lines().count(), 15);
        assert!(!pty.visible_text().contains("compacted 14"));
    }
    pty.write_all_retry(b"\x04").unwrap();
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(5), &mut pty)
            .unwrap()
            .success()
    );
    server.join().unwrap();
}

#[test]
fn tui_resume_picker_loads_selected_saved_session() {
    let temp = TempDir::new("dext-tui-resume-picker").expect("temp dir");
    let sandbox = temp.path().join("sandbox");
    let dext_home = temp.path().join("dext-home");
    let home = temp.path().join("home");
    let sessions = temp.path().join("sessions");
    for dir in [&sandbox, &dext_home, &home, &sessions] {
        fs::create_dir_all(dir).expect("create directory");
    }
    let fixture = include_str!("fixtures/state/sessions/v1.jsonl").replacen(
        '{',
        "{\"session_id\":\"1700000000-4242-abcdef012345\",",
        1,
    );
    fs::write(sessions.join("alpha.jsonl"), &fixture).expect("write alpha fixture");
    fs::write(sessions.join("beta.jsonl"), &fixture).expect("write beta fixture");
    fs::write(
        sessions.join("broken.jsonl"),
        "{\"model\":\"broken\",\"system\":\"fixture\"}\nnot-json\n",
    )
    .expect("write corrupt-history fixture");
    let mut pty = Pty::open(TUI_NARROW_COLS, TUI_NARROW_ROWS).expect("open pty");
    let mut child = spawn_dext_with_env(
        &pty,
        &sandbox,
        &dext_home,
        &home,
        &[(
            "DEXT_SESSIONS_DIR",
            sessions.to_str().expect("utf8 test path"),
        )],
    )
    .expect("spawn dext in pty");
    assert_visible(
        &mut pty,
        &mut child,
        "Type a request",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"/resume\r").expect("open picker");
    assert_visible(
        &mut pty,
        &mut child,
        "resume session",
        Duration::from_secs(5),
    );
    assert_visible(
        &mut pty,
        &mut child,
        "Named · alpha",
        Duration::from_secs(3),
    );
    assert_visible(
        &mut pty,
        &mut child,
        "2023-11-14 22:13:20 UTC",
        Duration::from_secs(3),
    );
    pty.write_all_retry(b"\x1b[B")
        .expect("select second session");
    assert_visible(
        &mut pty,
        &mut child,
        "▸ Named · beta",
        Duration::from_secs(3),
    );
    pty.write_all_retry(b"\r").expect("load selected session");
    assert_visible(&mut pty, &mut child, "beta.jsonl", Duration::from_secs(5));
    assert_visible(
        &mut pty,
        &mut child,
        "loaded 1 messages",
        Duration::from_secs(5),
    );
    let before_reopen = pty.capture.len();
    pty.write_all_retry(b"/resume\r").expect("reopen picker");
    assert_visible_since(
        &mut pty,
        &mut child,
        before_reopen,
        "broken.jsonl",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"\x1b[F")
        .expect("select corrupt-history session");
    pty.pump_for(&mut child, Duration::from_millis(150))
        .expect("let picker selection settle");
    pty.write_all_retry(b"\r").expect("attempt corrupt session");
    assert_visible(
        &mut pty,
        &mut child,
        "[resume error]",
        Duration::from_secs(5),
    );
    let before_status = pty.capture.len();
    pty.write_all_retry(b"/status\r")
        .expect("submit after failed resume");
    assert_visible_since(
        &mut pty,
        &mut child,
        before_status,
        "sandbox:",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"\x04").expect("quit");
    let status = wait_for_exit(&mut child, Duration::from_secs(5), &mut pty).expect("exit");
    assert!(status.success(), "{}", tail(&pty.visible_text(), 3000));
    assert_no_crash_text(&pty.visible_text());
}

#[test]
fn tui_resume_picker_loads_older_sessions_on_demand() {
    let temp = TempDir::new("dext-tui-resume-pages").expect("temp dir");
    let sandbox = temp.path().join("sandbox");
    let dext_home = temp.path().join("dext-home");
    let home = temp.path().join("home");
    let sessions = temp.path().join("sessions");
    for dir in [&sandbox, &dext_home, &home, &sessions] {
        fs::create_dir_all(dir).expect("create directory");
    }
    let fixture = include_str!("fixtures/state/sessions/v1.jsonl");
    for i in 0..64 {
        fs::write(sessions.join(format!("page-{i:02}.jsonl")), fixture).expect("write first page");
    }
    fs::write(sessions.join("tail.jsonl"), fixture).expect("write second page");
    let mut pty = Pty::open(TUI_COLS, TUI_ROWS).expect("open pty");
    let mut child = spawn_dext_with_env(
        &pty,
        &sandbox,
        &dext_home,
        &home,
        &[(
            "DEXT_SESSIONS_DIR",
            sessions.to_str().expect("utf8 test path"),
        )],
    )
    .expect("spawn dext in pty");
    assert_visible(
        &mut pty,
        &mut child,
        "Type a request",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"/resume\r").expect("open picker");
    assert_visible(
        &mut pty,
        &mut child,
        "Named · page-00",
        Duration::from_secs(5),
    );
    pty.write_all_retry(b"\x1b[F").expect("select load more");
    assert_visible(
        &mut pty,
        &mut child,
        "▸ Load more sessions",
        Duration::from_secs(3),
    );
    assert!(!pty.visible_text().contains("tail.jsonl"));
    let before_page = pty.capture.len();
    pty.write_all_retry(b"\r").expect("load second page");
    assert_visible_since(
        &mut pty,
        &mut child,
        before_page,
        "tail.jsonl",
        Duration::from_secs(3),
    );
    pty.write_all_retry(b"\r").expect("select older session");
    assert_visible(
        &mut pty,
        &mut child,
        "loaded 1 messages",
        Duration::from_secs(5),
    );
    let before_reopen = pty.capture.len();
    pty.write_all_retry(b"/resume\r").expect("reopen picker");
    assert_visible_since(
        &mut pty,
        &mut child,
        before_reopen,
        "resume session",
        Duration::from_secs(3),
    );
    pty.write_all_retry(b"\x1b[F")
        .expect("select load more again");
    assert_visible_since(
        &mut pty,
        &mut child,
        before_reopen,
        "Load more sessions",
        Duration::from_secs(3),
    );
    let before_page = pty.capture.len();
    pty.write_all_retry(b"\r").expect("load second page again");
    assert_visible_since(
        &mut pty,
        &mut child,
        before_page,
        "tail.jsonl",
        Duration::from_secs(3),
    );
    // The file can change after the picker has validated its header.
    let tail = sessions.join("tail.jsonl");
    fs::remove_file(&tail).expect("remove the selected file");
    let fifo = std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(tail.as_os_str()))
        .expect("test FIFO path");
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    pty.write_all_retry(b"\r").expect("select replaced session");
    assert_visible(
        &mut pty,
        &mut child,
        "session path is not a regular file",
        Duration::from_secs(3),
    );
    pty.write_all_retry(b"\x04").expect("quit");
    assert!(
        wait_for_exit(&mut child, Duration::from_secs(5), &mut pty)
            .expect("exit")
            .success()
    );
}

#[test]
fn tui_startup_does_not_wait_for_keyboard_capability_reply() {
    let temp = TempDir::new("dext-tui-keyboard").expect("temp dir");
    for (term, program, override_value, enhanced) in [
        ("xterm-kitty", "kitty", "auto", 1),
        ("tmux-256color", "kitty", "auto", 0),
        ("tmux-256color", "kitty", "1", 1),
        ("xterm-kitty", "kitty", "0", 0),
    ] {
        let mut pty = Pty::open(TUI_COLS, TUI_ROWS).expect("open pty");
        let mut child = spawn_dext_with_env(
            &pty,
            temp.path(),
            temp.path(),
            temp.path(),
            &[
                ("TERM", term),
                ("TERM_PROGRAM", program),
                ("DEXT_KEYBOARD_ENHANCEMENT", override_value),
            ],
        )
        .expect("spawn dext in pty");
        assert_visible(
            &mut pty,
            &mut child,
            "Type a request",
            Duration::from_secs(5),
        );
        assert_eq!(count_bytes(&pty.capture, b"\x1b[?u"), 0);
        assert_eq!(
            count_bytes(&pty.capture, b"\x1b[>1u"),
            enhanced,
            "startup mode: {term}, override {override_value}"
        );
        pty.write_all_retry(b"\x04").expect("quit");
        assert!(
            wait_for_exit(&mut child, Duration::from_secs(5), &mut pty)
                .expect("exit")
                .success()
        );
        assert_eq!(
            count_bytes(&pty.capture, b"\x1b[<1u"),
            enhanced,
            "shutdown mode: {term}, override {override_value}"
        );
    }
}

fn run_tui_smoke(cols: u16, rows: u16, exercise_help: bool) {
    let temp = TempDir::new("dext-tui-smoke").expect("temp dir");
    let sandbox = temp.path().join("sandbox");
    let dext_home = temp.path().join("dext-home");
    let home = temp.path().join("home");
    fs::create_dir_all(&sandbox).expect("sandbox");
    fs::create_dir_all(&dext_home).expect("dext home");
    fs::create_dir_all(&home).expect("home");

    let mut pty = Pty::open(cols, rows).expect("open pty");
    let mut child = spawn_dext(&pty, &sandbox, &dext_home, &home).expect("spawn dext in pty");

    assert_visible(&mut pty, &mut child, "◆ Dext  v", Duration::from_secs(5));
    assert_visible(&mut pty, &mut child, "Model", Duration::from_secs(2));
    assert_visible(&mut pty, &mut child, "Approval", Duration::from_secs(2));
    assert_visible(&mut pty, &mut child, "Tip", Duration::from_secs(2));
    assert_visible(
        &mut pty,
        &mut child,
        "Type a request…   @ files · / commands",
        Duration::from_secs(2),
    );

    if exercise_help {
        pty.write_all_retry(b"?").expect("send help key");
        assert_visible(&mut pty, &mut child, "keymap", Duration::from_secs(3));
        assert_visible(
            &mut pty,
            &mut child,
            "insertnewline",
            Duration::from_secs(2),
        );
        pty.write_all_retry(b"\x1b[F").expect("scroll help to end");
        assert_visible(
            &mut pty,
            &mut child,
            "Branch(master",
            Duration::from_secs(2),
        );
        pty.write_all_retry(b"\x1b").expect("close help");
        pty.pump_for(&mut child, Duration::from_millis(250))
            .expect("allow lone Esc to resolve before Ctrl+D");
        assert_visible(
            &mut pty,
            &mut child,
            "Type a request",
            Duration::from_secs(2),
        );
    }

    pty.write_all_retry(b"\x04").expect("send raw Ctrl+D");
    let status =
        wait_for_exit(&mut child, Duration::from_secs(5), &mut pty).expect("wait for dext exit");
    pty.read_available().expect("final pty drain");
    let visible = pty.visible_text();

    assert!(
        status.success(),
        "dext exited with {status}; visible tail:\n{}",
        tail(&visible, 3000)
    );
    assert_no_crash_text(&visible);
    assert!(
        !visible.contains("+12 chars"),
        "stale truncation/debug artifact visible at {cols}x{rows}:\n{}",
        tail(&visible, 3000)
    );
}

fn spawn_slow_openai_server() -> (
    String,
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock OpenAI server");
    let address = listener.local_addr().expect("mock server address");
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let mut saw_chat_request = false;
        for stream in listener.incoming() {
            let Ok(stream) = stream else {
                break;
            };
            if serve_mock_openai_request(stream, &release_rx) {
                saw_chat_request = true;
                break;
            }
        }
        assert!(saw_chat_request, "mock server never received chat request");
    });
    (format!("http://{address}"), release_tx, server)
}

fn read_mock_openai_request(stream: &mut TcpStream) -> Vec<u8> {
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .expect("set mock request timeout");
    let mut request = Vec::new();
    let mut buf = [0u8; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut buf).expect("read mock request headers");
        assert!(read > 0, "client closed before mock request headers");
        request.extend_from_slice(&buf[..read]);
    }
    let content_length = String::from_utf8_lossy(&request)
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    let body_start = request
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .map(|index| index + 4)
        .unwrap_or(request.len());
    while request.len().saturating_sub(body_start) < content_length {
        let read = stream.read(&mut buf).expect("read mock request body");
        assert!(read > 0, "client closed before mock request body");
        request.extend_from_slice(&buf[..read]);
    }

    request
}

fn serve_mock_openai_request(
    mut stream: TcpStream,
    release: &std::sync::mpsc::Receiver<()>,
) -> bool {
    let request = read_mock_openai_request(&mut stream);

    if !String::from_utf8_lossy(&request).starts_with("POST /v1/chat/completions ") {
        stream
            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .expect("write mock discovery response");
        return false;
    }

    stream
        .write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
        )
        .expect("write mock response headers");
    let thinking_frame = format!(
        "data: {{\"choices\":[{{\"delta\":{{\"reasoning_content\":{}}},\"finish_reason\":null}}]}}\n\n",
        serde_json::to_string("thinking-stream-first\nthinking stream open\n")
            .expect("encode mock thinking delta")
    );
    stream
        .write_all(thinking_frame.as_bytes())
        .expect("write first thinking delta");
    let first_frame = format!(
        "data: {{\"choices\":[{{\"delta\":{{\"content\":{}}},\"finish_reason\":null}}]}}\n\n",
        serde_json::to_string("streaming-first").expect("encode mock delta")
    );
    stream
        .write_all(first_frame.as_bytes())
        .expect("write first stream delta");
    stream.flush().expect("flush first stream delta");
    release
        .recv_timeout(Duration::from_secs(10))
        .expect("test did not release mock stream");
    stream
        .write_all(
            b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking-stream-second continues\\n\\nthinking-stream-last\",\"content\":\" streaming-last streaming-final verified output remains responsive after the populated-history resize burst and preserves editable input\"},\"finish_reason\":null}]}\n\n",
        )
        .expect("write delayed thinking and text delta");
    stream
        .write_all(
            b"data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )
        .expect("finish mock stream");
    stream.flush().expect("flush final stream delta");
    true
}

struct TestChild(Child);

impl std::ops::Deref for TestChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for TestChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for TestChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        // Panic cleanup does not depend on a working terminal reader.
        unsafe {
            libc::kill(-(self.0.id() as libc::pid_t), libc::SIGKILL);
        }
        let _ = self.0.kill();
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && matches!(self.0.try_wait(), Ok(None)) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn spawn_dext(pty: &Pty, sandbox: &Path, dext_home: &Path, home: &Path) -> io::Result<TestChild> {
    spawn_dext_with_env(pty, sandbox, dext_home, home, &[])
}

fn spawn_dext_with_env(
    pty: &Pty,
    sandbox: &Path,
    dext_home: &Path,
    home: &Path,
    extra_env: &[(&str, &str)],
) -> io::Result<TestChild> {
    spawn_dext_configured(pty, sandbox, dext_home, home, extra_env, false)
}

fn spawn_dext_configured(
    pty: &Pty,
    sandbox: &Path,
    dext_home: &Path,
    home: &Path,
    extra_env: &[(&str, &str)],
    persistent: bool,
) -> io::Result<TestChild> {
    let stdin = unsafe { File::from_raw_fd(dup_fd(pty.slave_file())?) };
    let stdout = unsafe { File::from_raw_fd(dup_fd(pty.slave_file())?) };
    let stderr = unsafe { File::from_raw_fd(dup_fd(pty.slave_file())?) };
    let path = std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"));

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_dext"));
    if !persistent {
        cmd.arg("--no-session");
    }
    cmd.arg("--cd")
        .arg(sandbox)
        .current_dir(sandbox)
        .env_clear()
        .env("PATH", path)
        .env("TERM", "xterm-256color")
        .env("TERM_PROGRAM", "Apple_Terminal")
        .env("COLORTERM", "truecolor")
        .env("LANG", "C")
        .env("HOME", home)
        .env("DEXT_HOME", dext_home)
        .env("DEXT_APPROVAL", "never")
        // Startup prewarms the provider connection; a public default endpoint makes exit
        // wait on DNS/network. Tests needing a live mock override these via extra_env.
        .env("DEXT_PROVIDER", "local")
        .env("DEXT_BASE_URL", "http://127.0.0.1:1")
        .env("DEXT_MODEL", "mock-model")
        .env("DEXT_MODEL_FORCE", "1")
        .stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));

    for (key, value) in extra_env {
        cmd.env(key, value);
    }
    unsafe {
        cmd.pre_exec(|| {
            // A real controlling PTY is required for macOS to deliver resize state consistently.
            if libc::setsid() == -1 {
                return Err(io::Error::last_os_error());
            }
            if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY as libc::c_ulong, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    cmd.spawn().map(TestChild)
}

fn terminate_child(pty: &mut Pty, child: &mut Child) {
    let pid = child.id() as libc::pid_t;
    unsafe {
        let _ = libc::kill(-pid, libc::SIGTERM);
    }
    std::thread::sleep(Duration::from_millis(50));
    unsafe {
        let _ = libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.kill();
    // Never block in wait(): a child that cannot finish exiting would hang the whole suite
    // until the CI job limit instead of reporting this test's failure.
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
        let _ = pty.read_available();
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_visible_since(
    pty: &mut Pty,
    child: &mut Child,
    offset: usize,
    needle: &str,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        pty.read_available()
            .expect("read PTY while waiting for new output");
        pty.answer_cursor_position_queries()
            .expect("answer PTY cursor query");
        if pty
            .capture
            .get(offset..)
            .is_some_and(|bytes| strip_ansi(&String::from_utf8_lossy(bytes)).contains(needle))
        {
            return;
        }
        if Instant::now() >= deadline || child.try_wait().expect("query child status").is_some() {
            let visible = pty.visible_text();
            terminate_child(pty, child);
            panic!(
                "did not see new {needle:?} within {timeout:?}; visible tail:\n{}",
                tail(&visible, 3000)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn assert_visible(pty: &mut Pty, child: &mut Child, needle: &str, timeout: Duration) {
    let found = pty
        .wait_for(child, needle, timeout)
        .unwrap_or_else(|err| panic!("waiting for {needle:?} failed: {err}"));
    if !found {
        let visible = pty.visible_text();
        terminate_child(pty, child);
        panic!(
            "did not see {needle:?} within {timeout:?}; visible tail:\n{}",
            tail(&visible, 3000)
        );
    }
}

fn wait_for_exit(
    child: &mut Child,
    timeout: Duration,
    pty: &mut Pty,
) -> io::Result<std::process::ExitStatus> {
    let deadline = Instant::now() + timeout;
    loop {
        pty.read_available()?;
        pty.answer_cursor_position_queries()?;
        if let Some(status) = child.try_wait()? {
            pty.read_available()?;
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let visible = pty.visible_text();
            terminate_child(pty, child);
            panic!(
                "dext did not exit within {timeout:?}; visible tail:\n{}",
                tail(&visible, 3000)
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn assert_no_crash_text(visible: &str) {
    for needle in [
        "panicked at",
        "thread 'main' panicked",
        "[dext crash snapshot",
        "[error]",
    ] {
        assert!(
            !visible.contains(needle),
            "unexpected crash/error marker {needle:?}; visible tail:\n{}",
            tail(visible, 3000)
        );
    }
}

fn byte_offsets(haystack: &[u8], needle: &[u8]) -> Vec<usize> {
    if needle.is_empty() {
        return Vec::new();
    }
    haystack
        .windows(needle.len())
        .enumerate()
        .filter_map(|(index, window)| (window == needle).then_some(index))
        .collect()
}

fn absolute_paint_row(capture: &[u8], needle: &str) -> Option<usize> {
    let end = byte_offsets(capture, needle.as_bytes()).last().copied()?;
    let mut row = None;
    let mut offset = 0;
    while offset < end {
        if capture[offset..].starts_with(b"\x1b[") {
            let start = offset + 2;
            let final_offset = capture
                .get(start..end)?
                .iter()
                .position(|byte| (b'@'..=b'~').contains(byte))?
                + start;
            match capture[final_offset] {
                b'H' | b'f' => {
                    let params = std::str::from_utf8(&capture[start..final_offset]).ok()?;
                    let first = params.split(';').next()?;
                    row = Some(if first.is_empty() {
                        1
                    } else {
                        first.parse::<usize>().ok()?.max(1)
                    });
                }
                // This checks explicit repaint coordinates, not a terminal emulator.
                b'A' | b'B' | b'E' | b'F' | b'd' | b'e' | b'r' | b'S' | b'T' | b'L' | b'M'
                | b'u' => row = None,
                _ => {}
            }
            offset = final_offset + 1;
        } else if capture[offset] == b'\x1b' {
            row = None;
            offset += 2;
        } else {
            if capture[offset] == b'\n' {
                row = None;
            }
            offset += 1;
        }
    }
    row
}

fn assert_response_painted_below_activity(capture: &[u8], marker: &str) {
    let activity =
        absolute_paint_row(capture, "Responding  ·  ").expect("absolute activity repaint");
    let response = absolute_paint_row(capture, marker).expect("absolute live response repaint");
    assert!(
        activity < response,
        "activity row {activity}, response row {response}"
    );
}

#[test]
fn response_repaint_coordinates_distinguish_status_order_and_reject_ambiguous_moves() {
    let expected = b"\x1b[8;1H\x1b[33mResponding  \xc2\xb7  0s\x1b[9;1H\x1b[0mlive-tail";
    assert_response_painted_below_activity(expected, "live-tail");
    let reversed = b"\x1b[9;1HResponding  \xc2\xb7  0s\x1b[8;1Hlive-tail";
    assert!(
        absolute_paint_row(reversed, "Responding").unwrap()
            > absolute_paint_row(reversed, "live-tail").unwrap()
    );
    for ambiguous in [
        b"live-tail".as_slice(),
        b"\x1b[8;1H\n live-tail",
        b"\x1b[8;1H\x1b[2Blive-tail",
        b"\x1b[8;1H\x1b8live-tail",
    ] {
        assert_eq!(absolute_paint_row(ambiguous, "live-tail"), None);
    }
    assert_eq!(absolute_paint_row(expected, "missing"), None);
}

fn resize_replay_transactions(capture: &[u8]) -> Result<Vec<&[u8]>, &'static str> {
    const BEGIN: &[u8] = b"\x1b[?2026h";
    const END: &[u8] = b"\x1b[?2026l";
    let mut transactions = Vec::new();
    let mut start = None;
    let mut cleared = false;
    let mut purged = false;
    let mut offset = 0;
    while offset < capture.len() {
        let bytes = &capture[offset..];
        if bytes.starts_with(BEGIN) {
            if start.replace(offset).is_some() {
                return Err("nested synchronized transaction");
            }
            cleared = false;
            purged = false;
            offset += BEGIN.len();
        } else if bytes.starts_with(END) {
            if let Some(begin) = start.take()
                && cleared
            {
                if !purged {
                    return Err("resize clear has no paired scrollback purge");
                }
                transactions.push(&capture[begin..offset + END.len()]);
            }
            offset += END.len();
        } else if bytes.starts_with(b"\x1b[2J") {
            if start.is_none() || cleared {
                return Err("resize clear is unowned or duplicated");
            }
            cleared = true;
            offset += b"\x1b[2J".len();
        } else if bytes.starts_with(b"\x1b[3J") {
            if start.is_none() || !cleared || purged {
                return Err("scrollback purge is unowned, unpaired or duplicated");
            }
            purged = true;
            offset += b"\x1b[3J".len();
        } else {
            offset += 1;
        }
    }
    if start.is_some() && cleared {
        return Err("resize replay has not completed its synchronized transaction");
    }
    Ok(transactions)
}

fn resize_replay_clear_after_count(capture: &[u8]) -> usize {
    resize_replay_transactions(capture)
        .expect("complete synchronized resize replay")
        .iter()
        .map(|transaction| {
            count_bytes(transaction, b"\x1b[J") + count_bytes(transaction, b"\x1b[0J")
        })
        .sum()
}

fn assert_resize_replay_complete(
    pty: &mut Pty,
    child: &mut Child,
    offset: usize,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        pty.read_available().expect("read resize replay");
        pty.answer_cursor_position_queries()
            .expect("answer resize cursor query");
        let capture = pty.capture.get(offset..).unwrap_or_default();
        if resize_replay_transactions(capture).is_ok_and(|transactions| !transactions.is_empty()) {
            return;
        }
        if Instant::now() >= deadline || child.try_wait().expect("query resize child").is_some() {
            let output = strip_ansi(&String::from_utf8_lossy(capture));
            terminate_child(pty, child);
            panic!("resize replay did not complete within {timeout:?}:\n{output}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn assert_resize_replay_settled_at(
    pty: &mut Pty,
    child: &mut Child,
    offset: usize,
    cols: u16,
    timeout: Duration,
) {
    let deadline = Instant::now() + timeout;
    loop {
        pty.read_available().expect("read resize replay");
        pty.answer_cursor_position_queries()
            .expect("answer resize cursor query");
        let capture = pty.capture.get(offset..).unwrap_or_default();
        if resize_replay_settled_at(capture, cols) {
            return;
        }
        if Instant::now() >= deadline || child.try_wait().expect("query resize child").is_some() {
            let output = strip_ansi(&String::from_utf8_lossy(capture));
            terminate_child(pty, child);
            panic!("resize replay did not settle at {cols} columns within {timeout:?}:\n{output}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// True once the newest complete replay was rendered at `cols` and no synchronized update
/// is still open, so a capture offset taken now starts at a transaction boundary.
fn resize_replay_settled_at(capture: &[u8], cols: u16) -> bool {
    let Ok(replays) = resize_replay_transactions(capture) else {
        return false;
    };
    let open =
        byte_offsets(capture, b"\x1b[?2026h").last() > byte_offsets(capture, b"\x1b[?2026l").last();
    // The welcome banner rule spans the replay width minus its two margin cells.
    !open
        && replays.last().copied().and_then(replay_banner_rule_cells)
            == Some(usize::from(cols).saturating_sub(2))
}

fn replay_banner_rule_cells(replay: &[u8]) -> Option<usize> {
    let text = strip_ansi(&String::from_utf8_lossy(replay));
    let banner = &text[text.find("◆ Dext  v")?..];
    let rule = &banner[banner.find('─')?..];
    Some(rule.chars().take_while(|&ch| ch == '─').count())
}

#[test]
fn resize_replay_settles_only_after_final_width_replay_closes() {
    let replay = |cols: usize| {
        format!(
            "\x1b[?2026h\x1b[2J\x1b[3J ◆ Dext  v0\r\n {}\r\nhistory\x1b[?2026l",
            "─".repeat(cols - 2)
        )
        .into_bytes()
    };
    let begin = b"\x1b[?2026h".as_slice();
    let intermediate = replay(100);
    assert!(!resize_replay_settled_at(&intermediate, 80));
    let late_begin = [intermediate.as_slice(), begin].concat();
    assert!(resize_replay_transactions(&late_begin).is_ok());
    assert!(!resize_replay_settled_at(&late_begin, 80));
    let late_clear = [late_begin.as_slice(), b"\x1b[2J\x1b[3J".as_slice()].concat();
    assert!(!resize_replay_settled_at(&late_clear, 80));
    // A baseline taken after a dangling begin can never parse the split replay.
    assert!(resize_replay_transactions(&replay(80)[begin.len()..]).is_err());
    let settled = [intermediate.as_slice(), replay(80).as_slice()].concat();
    assert!(resize_replay_settled_at(&settled, 80));
    let redraw = [settled.as_slice(), begin, b"redraw".as_slice()].concat();
    assert!(!resize_replay_settled_at(&redraw, 80));
    let closed = [redraw.as_slice(), b"\x1b[?2026l".as_slice()].concat();
    assert!(resize_replay_settled_at(&closed, 80));
}

#[test]
fn resize_replay_accounting_excludes_unrelated_clears_and_rejects_partial_output() {
    let complete = b"\x1b[J\x1b[?2026h\x1b[2J\x1b[3Jbanner\x1b[J\x1b[0J\x1b[?2026l\x1b[J";
    let transactions = resize_replay_transactions(complete).unwrap();
    assert_eq!(transactions.len(), 1);
    assert_eq!(count_bytes(transactions[0], b"\x1b[J"), 1);
    assert_eq!(count_bytes(transactions[0], b"\x1b[0J"), 1);
    assert_eq!(resize_replay_clear_after_count(complete), 2);
    assert!(resize_replay_transactions(b"\x1b[?2026h\x1b[2J\x1b[2J\x1b[?2026l").is_err());
    assert!(resize_replay_transactions(b"\x1b[?2026h\x1b[2J\x1b[3Jpartial").is_err());
    assert!(resize_replay_transactions(b"\x1b[2J\x1b[3Junowned").is_err());
    let multiple = [complete.as_slice(), complete.as_slice()].concat();
    assert_eq!(resize_replay_transactions(&multiple).unwrap().len(), 2);
    assert_eq!(resize_replay_clear_after_count(&multiple), 4);
    let redraw = b"\x1b[?2026hredraw\x1b[J\x1b[?2026l";
    let interleaved = [redraw.as_slice(), complete.as_slice(), redraw.as_slice()].concat();
    assert_eq!(resize_replay_clear_after_count(&interleaved), 2);
    for malformed in [
        b"\x1b[?2026h\x1b[2J\x1b[?2026l".as_slice(),
        b"\x1b[?2026h\x1b[3J\x1b[2J\x1b[?2026l".as_slice(),
        b"\x1b[?2026h\x1b[2J\x1b[3J\x1b[3J\x1b[?2026l".as_slice(),
        b"\x1b[?2026h\x1b[?2026h\x1b[2J\x1b[3J\x1b[?2026l".as_slice(),
    ] {
        assert!(
            resize_replay_transactions(malformed).is_err(),
            "{malformed:?}"
        );
    }
    let end_start = byte_offsets(complete, b"\x1b[?2026l")[0];
    let clear_end = byte_offsets(complete, b"\x1b[2J")[0] + b"\x1b[2J".len();
    for length in clear_end..end_start + b"\x1b[?2026l".len() {
        assert!(
            resize_replay_transactions(&complete[..length]).is_err(),
            "accepted partial replay at byte {length}"
        );
    }
}

fn assert_resize_resets_clear_before_purge_and_replay_one_banner(
    capture: &[u8],
    expected_resets: usize,
) {
    let clears = byte_offsets(capture, b"\x1b[2J");
    let purges = byte_offsets(capture, b"\x1b[3J");
    assert_eq!(clears.len(), expected_resets, "unexpected display clears");
    assert_eq!(
        purges.len(),
        expected_resets,
        "unexpected scrollback purges"
    );

    for index in 0..expected_resets {
        assert!(
            clears[index] < purges[index] && (index == 0 || purges[index - 1] < clears[index]),
            "reset {index} did not clear the visible display before purging scrollback"
        );
        let segment_end = clears.get(index + 1).copied().unwrap_or(capture.len());
        let replay = strip_ansi(&String::from_utf8_lossy(
            &capture[purges[index] + b"\x1b[3J".len()..segment_end],
        ));
        assert_eq!(
            replay.matches("◆ Dext  v").count(),
            1,
            "reset {index} did not replay exactly one Dext intro: {replay:?}"
        );
    }
}

fn resize_clear_after_bound(
    rendered_row_budget: usize,
    max_replay_count: usize,
    chunk_rows: usize,
    resize_events: usize,
) -> usize {
    let item_boundary_chunks = rendered_row_budget
        .div_ceil(chunk_rows.max(1))
        .saturating_add(1);
    max_replay_count
        .saturating_mul(item_boundary_chunks.saturating_add(1))
        .saturating_add(resize_events)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TerminalIoCounts {
    dsr_queries: usize,
    clear_all: usize,
    purge_scrollback: usize,
    clear_after_cursor: usize,
    clear_current_line: usize,
}

impl std::ops::Sub for TerminalIoCounts {
    type Output = Self;

    fn sub(self, earlier: Self) -> Self {
        Self {
            dsr_queries: self.dsr_queries.saturating_sub(earlier.dsr_queries),
            clear_all: self.clear_all.saturating_sub(earlier.clear_all),
            purge_scrollback: self
                .purge_scrollback
                .saturating_sub(earlier.purge_scrollback),
            clear_after_cursor: self
                .clear_after_cursor
                .saturating_sub(earlier.clear_after_cursor),
            clear_current_line: self
                .clear_current_line
                .saturating_sub(earlier.clear_current_line),
        }
    }
}

struct Pty {
    master: File,
    slave: File,
    capture: Vec<u8>,
    dsr_queries: usize,
    dsr_scan_pos: usize,
}

impl Pty {
    fn open(cols: u16, rows: u16) -> io::Result<Self> {
        let mut master = -1;
        let mut slave = -1;
        #[cfg(target_os = "macos")]
        let mut winsize = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        #[cfg(not(target_os = "macos"))]
        let winsize = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::openpty(
                &mut master,
                &mut slave,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                {
                    #[cfg(target_os = "macos")]
                    {
                        &mut winsize
                    }
                    #[cfg(not(target_os = "macos"))]
                    {
                        &winsize
                    }
                },
            )
        };
        if rc == -1 {
            return Err(io::Error::last_os_error());
        }
        let master = unsafe { File::from_raw_fd(master) };
        let slave = unsafe { File::from_raw_fd(slave) };
        // openpty descriptors are inheritable. A fixture child holding another test's PTY keeps
        // that terminal open after its test ends, so neither child gets SIGHUP and both leak.
        set_cloexec(master.as_raw_fd())?;
        set_cloexec(slave.as_raw_fd())?;
        set_nonblocking(master.as_raw_fd())?;
        Ok(Self {
            master,
            slave,
            capture: Vec::new(),
            dsr_queries: 0,
            dsr_scan_pos: 0,
        })
    }

    fn slave_file(&self) -> &File {
        &self.slave
    }

    fn read_available(&mut self) -> io::Result<()> {
        let mut buf = [0u8; 4096];
        loop {
            match self.master.read(&mut buf) {
                Ok(0) => return Ok(()),
                Ok(n) => self.capture.extend_from_slice(&buf[..n]),
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(err) if err.raw_os_error() == Some(libc::EIO) => return Ok(()),
                Err(err) => return Err(err),
            }
        }
    }

    fn wait_for(&mut self, child: &mut Child, needle: &str, timeout: Duration) -> io::Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            self.read_available()?;
            self.answer_cursor_position_queries()?;
            if self.visible_text().contains(needle) {
                return Ok(true);
            }
            if child.try_wait()?.is_some() {
                self.read_available()?;
                return Ok(self.visible_text().contains(needle));
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn wait_for_clear_all(
        &mut self,
        child: &mut Child,
        minimum: usize,
        timeout: Duration,
    ) -> io::Result<bool> {
        let deadline = Instant::now() + timeout;
        loop {
            self.read_available()?;
            self.answer_cursor_position_queries()?;
            if self.terminal_io_counts().clear_all >= minimum {
                return Ok(true);
            }
            if child.try_wait()?.is_some() {
                self.read_available()?;
                return Ok(self.terminal_io_counts().clear_all >= minimum);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn pump_for(&mut self, child: &mut Child, duration: Duration) -> io::Result<()> {
        let deadline = Instant::now() + duration;
        loop {
            self.read_available()?;
            self.answer_cursor_position_queries()?;
            if let Some(status) = child.try_wait()? {
                return Err(io::Error::other(format!(
                    "dext exited while pumping PTY: {status}; visible tail: {}",
                    tail(&self.visible_text(), 1000)
                )));
            }
            if Instant::now() >= deadline {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn resize(&self, child: &Child, cols: u16, rows: u16) -> io::Result<()> {
        let winsize = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let rc = unsafe {
            libc::ioctl(
                self.slave.as_raw_fd(),
                libc::TIOCSWINSZ as libc::c_ulong,
                &winsize,
            )
        };
        if rc == -1 {
            return Err(io::Error::last_os_error());
        }
        let rc = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGWINCH) };
        if rc == -1 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn terminal_io_counts(&self) -> TerminalIoCounts {
        TerminalIoCounts {
            dsr_queries: self.dsr_queries,
            clear_all: count_bytes(&self.capture, b"\x1b[2J"),
            purge_scrollback: count_bytes(&self.capture, b"\x1b[3J"),
            clear_after_cursor: count_bytes(&self.capture, b"\x1b[J")
                + count_bytes(&self.capture, b"\x1b[0J"),
            clear_current_line: count_bytes(&self.capture, b"\x1b[2K"),
        }
    }

    fn answer_cursor_position_queries(&mut self) -> io::Result<()> {
        let query = b"\x1b[6n";
        let mut replies = 0usize;
        while self.capture.len().saturating_sub(self.dsr_scan_pos) >= query.len() {
            if self.capture[self.dsr_scan_pos..].starts_with(query) {
                replies += 1;
                self.dsr_scan_pos += query.len();
            } else {
                self.dsr_scan_pos += 1;
            }
        }
        self.dsr_queries = self.dsr_queries.saturating_add(replies);
        for _ in 0..replies {
            self.write_all_retry(b"\x1b[1;1R")?;
        }
        Ok(())
    }

    fn write_all_retry(&mut self, bytes: &[u8]) -> io::Result<()> {
        let mut written = 0;
        while written < bytes.len() {
            match self.master.write(&bytes[written..]) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "pty write returned 0",
                    ));
                }
                Ok(n) => written += n,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(err) => return Err(err),
            }
        }
        self.master.flush()
    }

    fn visible_text(&self) -> String {
        strip_ansi(&String::from_utf8_lossy(&self.capture))
    }
}

fn dup_fd(file: &File) -> io::Result<std::os::fd::RawFd> {
    let duped = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if duped == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(duped)
    }
}

#[test]
fn pty_descriptors_are_not_inherited_by_fixture_children() {
    let pty = Pty::open(TUI_COLS, TUI_ROWS).expect("open pty");
    let duped = unsafe { File::from_raw_fd(dup_fd(pty.slave_file()).expect("dup slave")) };
    for fd in [
        pty.master.as_raw_fd(),
        pty.slave.as_raw_fd(),
        duped.as_raw_fd(),
    ] {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(
            flags != -1 && flags & libc::FD_CLOEXEC != 0,
            "fd {fd} would leak into spawned children"
        );
    }
}

fn set_cloexec(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags == -1 || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags == -1 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn count_bytes(haystack: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() {
        return 0;
    }
    haystack
        .windows(needle.len())
        .filter(|window| *window == needle)
        .count()
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if ('@'..='~').contains(&c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    let mut prev_esc = false;
                    for c in chars.by_ref() {
                        if c == '\u{7}' || (prev_esc && c == '\\') {
                            break;
                        }
                        prev_esc = c == '\u{1b}';
                    }
                }
                Some(_) => {
                    chars.next();
                }
                None => {}
            }
            continue;
        }
        if ch == '\r' || ch == '\n' || ch == '\t' || !ch.is_control() {
            out.push(ch);
        }
    }
    out
}

fn tail(s: &str, max_chars: usize) -> String {
    let mut chars: Vec<char> = s.chars().rev().take(max_chars).collect();
    chars.reverse();
    chars.into_iter().collect()
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> io::Result<Self> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        // macOS SystemTime has microsecond resolution, so tests sharing a prefix can start
        // in the same tick and would otherwise share (and delete) one fixture directory.
        static NEXT_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("{prefix}-{}-{nanos}-{id}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}
