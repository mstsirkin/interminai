// Tests for the TERMINAL command: human terminal attach

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command as ProcessCommand, Stdio};
use std::thread;
use std::time::Duration;
use tempfile::TempDir;

mod common;
use common::{interminai_client_bin, interminai_server_bin, emulator_args};

/// Start a session (daemon mode) running the given command and wait
/// for the socket to come up
fn start_session(socket_path: &std::path::Path, command: &str, extra_args: &[&str]) {
    let socket = socket_path.to_str().unwrap().to_string();
    let cmd = command.to_string();
    let extra_args: Vec<String> = extra_args.iter().map(|s| s.to_string()).collect();

    let handle = thread::spawn(move || {
        let output = ProcessCommand::new(interminai_server_bin())
            .arg("start")
            .args(emulator_args())
            .args(extra_args)
            .arg("--socket")
            .arg(&socket)
            .arg("--")
            .arg("sh")
            .arg("-c")
            .arg(&cmd)
            .output()
            .expect("Failed to execute interminai");
        assert!(
            output.status.success(),
            "start failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    });

    // Wait for the socket to appear
    for _ in 0..100 {
        if socket_path.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(socket_path.exists(), "Daemon socket did not appear");
    handle.join().expect("start thread panicked");
}

/// Spawn a terminal client with piped stdio
fn spawn_terminal_client(socket_path: &std::path::Path, args: &[&str], term: &str) -> std::process::Child {
    ProcessCommand::new(interminai_client_bin())
        .arg("terminal")
        .arg("--socket")
        .arg(socket_path.to_str().unwrap())
        .args(args)
        .env("TERM", term)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to spawn terminal client")
}

/// Send a TERMINAL request over a raw socket connection, return the
/// response line (checked by substring - the format here is fixed)
fn terminal_request(socket_path: &std::path::Path, request: &str) -> String {
    let mut stream = UnixStream::connect(socket_path).expect("Failed to connect");
    stream.write_all(request.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    line
}

/// Response status checks that work with both compact (Rust) and
/// spaced (Python json.dumps) JSON formatting
fn status_ok(line: &str) -> bool {
    line.contains("\"status\":\"ok\"") || line.contains("\"status\": \"ok\"")
}

fn status_error(line: &str) -> bool {
    line.contains("\"status\":\"error\"") || line.contains("\"status\": \"error\"")
}

/// Run a client command and return (exit success, combined output)
fn run_client(socket_path: &std::path::Path, args: &[&str]) -> (bool, String) {
    let output = ProcessCommand::new(interminai_client_bin())
        .args(args)
        .arg("--socket")
        .arg(socket_path.to_str().unwrap())
        .output()
        .expect("Failed to run client command");
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    (output.status.success(), text)
}

/// Write `input` to the client's stdin, then poll its stdout until it
/// contains `needle` (or the timeout passes). Returns the collected
/// stdout and the stdin handle, still open - drop it to detach.
/// Waiting for observable state keeps the tests robust against slow
/// implementations (e.g. the Python one under parallel test load).
fn client_until_marker(
    child: &mut std::process::Child,
    input: &[u8],
    needle: &str,
    timeout: Duration,
) -> (String, std::process::ChildStdin) {
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(input).unwrap();
    stdin.flush().unwrap();

    use std::os::fd::OwnedFd;
    let stdout_fd: OwnedFd = child.stdout.take().unwrap().into();
    let mut stdout = std::fs::File::from(stdout_fd);

    // Reader thread: the pipe only offers blocking reads, so collect
    // chunks in the background and poll the channel for the marker
    let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut collected: Vec<u8> = Vec::new();
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(data) => {
                collected.extend_from_slice(&data);
                if String::from_utf8_lossy(&collected).contains(needle) {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    (String::from_utf8_lossy(&collected).into_owned(), stdin)
}

#[test]
fn test_terminal_attach_relay() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("relay.sock");
    start_session(&socket_path, "cat", &[]);

    let mut child = spawn_terminal_client(&socket_path, &[], "xterm-256color");
    let (stdout, stdin) =
        client_until_marker(&mut child, b"hello attach\n", "hello attach", Duration::from_secs(10));
    drop(stdin);

    let status = child.wait().expect("client wait failed");
    assert!(status.success(), "client failed");
    assert!(
        stdout.contains("hello attach"),
        "echo not forwarded to client: {:?}",
        stdout
    );

    // Session must still be running after detach
    let (ok, _) = run_client(&socket_path, &["status"]);
    assert!(ok);

    // Screen shows the echoed line
    let (_, text) = run_client(&socket_path, &["output", "--no-color"]);
    assert!(text.contains("hello attach"), "screen missing echo: {}", text);

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

#[test]
fn test_terminal_ro_drops_input() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("ro.sock");
    start_session(&socket_path, "cat", &[]);

    let mut child = spawn_terminal_client(&socket_path, &["--ro"], "xterm-256color");
    // No echo will ever come back in ro mode; give it a while to prove
    // the negative, then detach
    let (stdout, stdin) = client_until_marker(
        &mut child,
        b"must not pass\n",
        "impossible marker",
        Duration::from_secs(2),
    );
    drop(stdin);

    let status = child.wait().expect("client wait failed");
    assert!(status.success());
    assert!(!stdout.contains("must not pass"), "ro forwarded input: {:?}", stdout);

    let (_, text) = run_client(&socket_path, &["output", "--no-color"]);
    assert!(!text.contains("must not pass"), "ro input reached the PTY: {}", text);

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

#[test]
fn test_terminal_single_attachment() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("single.sock");
    start_session(&socket_path, "cat", &[]);

    // First client stays attached; confirm by seeing its echo
    let mut first = spawn_terminal_client(&socket_path, &[], "xterm-256color");
    let (_, first_stdin) = client_until_marker(
        &mut first,
        b"first client\n",
        "first client",
        Duration::from_secs(10),
    );

    // Second client must be rejected
    let second = ProcessCommand::new(interminai_client_bin())
        .arg("terminal")
        .arg("--socket")
        .arg(socket_path.to_str().unwrap())
        .env("TERM", "xterm-256color")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("second client failed to run");
    assert!(!second.status.success(), "second attach should fail");
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("already attached"),
        "wrong error: {}",
        String::from_utf8_lossy(&second.stderr)
    );

    // Detach the first client, then a new attach must succeed
    drop(first_stdin);
    first.wait().expect("first client wait failed");
    let mut third = spawn_terminal_client(&socket_path, &[], "xterm-256color");
    let (stdout, stdin) = client_until_marker(
        &mut third,
        b"third client\n",
        "third client",
        Duration::from_secs(10),
    );
    drop(stdin);
    let status = third.wait().expect("third client wait failed");
    assert!(status.success(), "re-attach after detach failed");
    assert!(stdout.contains("third client"), "re-attach relay broken: {:?}", stdout);

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

#[test]
fn test_terminal_term_check() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("term.sock");
    start_session(&socket_path, "cat", &["--term", "xterm-256color"]);

    // Incapable TERM is rejected
    let mut child = spawn_terminal_client(&socket_path, &[], "dumb");
    stdin_write_and_close(&mut child, b"data\n");
    let output = child.wait_with_output().expect("client wait failed");
    assert!(!output.status.success(), "dumb TERM should fail");
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("cannot render"),
        "wrong error: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // --ignore-term overrides the check
    let mut child = spawn_terminal_client(&socket_path, &["--ignore-term"], "dumb");
    stdin_write_and_close(&mut child, b"ignored term\n");
    thread::sleep(Duration::from_millis(500));
    let output = child.wait_with_output().expect("client wait failed");
    assert!(
        output.status.success(),
        "--ignore-term failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

#[test]
fn test_terminal_resize_and_restore() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("resize.sock");
    start_session(&socket_path, "cat", &[]);

    // Attach with a resize request over the raw protocol
    let mut stream = UnixStream::connect(&socket_path).expect("Failed to connect");
    let request = r#"{"type":"TERMINAL","term":"xterm-256color","cols":100,"rows":30}"#;
    stream.write_all(request.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(status_ok(&line), "attach failed: {}", line);

    // Session resized to the requested size
    thread::sleep(Duration::from_millis(200));
    let (_, text) = run_client(&socket_path, &["status"]);
    assert!(text.contains("Size: 100x30"), "session not resized: {}", text);

    // Detach by closing the connection: size restored
    drop(stream);
    thread::sleep(Duration::from_millis(300));
    let (_, text) = run_client(&socket_path, &["status"]);
    assert!(text.contains("Size: 80x24"), "size not restored: {}", text);

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

#[test]
fn test_terminal_keep_size() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("keep.sock");
    start_session(&socket_path, "cat", &[]);

    let mut stream = UnixStream::connect(&socket_path).expect("Failed to connect");
    let request = r#"{"type":"TERMINAL","term":"xterm-256color","cols":100,"rows":30,"keep_size":true}"#;
    stream.write_all(request.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(status_ok(&line), "attach failed: {}", line);
    drop(stream);

    thread::sleep(Duration::from_millis(300));
    let (_, text) = run_client(&socket_path, &["status"]);
    assert!(text.contains("Size: 100x30"), "size should be kept: {}", text);

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

#[test]
fn test_terminal_term_check_raw_protocol() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("rawterm.sock");
    start_session(&socket_path, "cat", &["--term", "xterm-256color"]);

    // A capable TERM is accepted
    let response = terminal_request(
        &socket_path,
        r#"{"type":"TERMINAL","term":"xterm-256color"}"#,
    );
    assert!(status_ok(&response), "attach failed: {}", response);

    // An incapable TERM is rejected with a helpful error
    thread::sleep(Duration::from_millis(200));
    let response = terminal_request(
        &socket_path,
        r#"{"type":"TERMINAL","term":"vt100"}"#,
    );
    assert!(
        status_error(&response) && response.contains("cannot render"),
        "expected capability error, got: {}",
        response,
    );

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

#[test]
fn test_terminal_query_filtered_by_default() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("filter.sock");
    start_session(&socket_path, "cat", &[]);

    // Send a DSR query through the attached client: cat echoes it,
    // but the echo must be filtered (the daemon answers the query
    // itself and the response comes back through cat)
    let mut child = spawn_terminal_client(&socket_path, &[], "xterm-256color");
    let (stdout, stdin) = client_until_marker(
        &mut child,
        b"\x1b[6nmarker\n",
        "R",
        Duration::from_secs(10),
    );
    drop(stdin);
    let status = child.wait().expect("client wait failed");
    assert!(status.success(), "client failed");

    assert!(
        !stdout.contains("\x1b[6n"),
        "query reached the attached terminal: {:?}",
        stdout
    );
    assert!(
        stdout.contains('R'),
        "DSR response not forwarded to the attached terminal: {:?}",
        stdout
    );

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

#[test]
fn test_terminal_query_passthrough() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("pass.sock");
    start_session(&socket_path, "cat", &[]);

    // With --passthrough the raw query flows to the attached terminal
    // and the daemon does not answer it
    let mut child = spawn_terminal_client(&socket_path, &["--passthrough"], "xterm-256color");
    let (stdout, stdin) = client_until_marker(
        &mut child,
        b"\x1b[6nmarker\n",
        "\x1b[6n",
        Duration::from_secs(10),
    );
    drop(stdin);
    let status = child.wait().expect("client wait failed");
    assert!(status.success(), "client failed");
    assert!(
        stdout.contains("\x1b[6n"),
        "query not passed through: {:?}",
        stdout
    );

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

/// Poll a session's reported size (from `status`) until it matches or
/// the timeout passes
fn wait_for_size(socket_path: &std::path::Path, want: &str, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let (_, text) = run_client(socket_path, &["status"]);
        if text.contains(&format!("Size: {}", want)) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "session size did not become {}; last status: {}",
            want,
            text
        );
        thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn test_terminal_follows_resize() {
    // Nested interminai: session B runs the terminal client attached
    // to session A, so the client's stdin is B's PTY - a real
    // terminal. Resizing B sends the client a SIGWINCH, which it must
    // follow by resizing A.
    let dir_a = TempDir::new().expect("Failed to create temp dir");
    let socket_a = dir_a.path().join("a.sock");
    start_session(&socket_a, "cat", &[]);

    let dir_b = TempDir::new().expect("Failed to create temp dir");
    let socket_b = dir_b.path().join("b.sock");
    let socket_a_str = socket_a.to_str().unwrap().to_string();
    let socket_b_str = socket_b.to_str().unwrap().to_string();
    let handle = thread::spawn(move || {
        let output = ProcessCommand::new(interminai_server_bin())
            .arg("start")
            .args(emulator_args())
            .arg("--socket")
            .arg(&socket_b_str)
            // B's app is the terminal client, attached to A.
            // B's size differs from A's default so the attach resize
            // is observable.
            .arg("--size")
            .arg("90x30")
            .arg("--")
            .arg(interminai_client_bin())
            .arg("terminal")
            .arg("--socket")
            .arg(&socket_a_str)
            .output()
            .expect("Failed to start session B");
        assert!(
            output.status.success(),
            "session B failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    });
    for _ in 0..100 {
        if socket_b.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(socket_b.exists(), "Session B socket did not appear");

    // Attach resizes A to B's size
    wait_for_size(&socket_a, "90x30", Duration::from_secs(15));

    // Resizing B must propagate to A via SIGWINCH
    let (ok, _) = run_client(&socket_b, &["resize", "--size", "100x40"]);
    assert!(ok, "resizing session B failed");
    wait_for_size(&socket_a, "100x40", Duration::from_secs(15));

    // Detaching restores A's original size
    let (ok, _) = run_client(&socket_b, &["stop"]);
    assert!(ok);
    handle.join().expect("session B thread panicked");
    wait_for_size(&socket_a, "80x24", Duration::from_secs(5));

    let (ok, _) = run_client(&socket_a, &["stop"]);
    assert!(ok);
}

#[test]
fn test_terminal_disconnect() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("disconnect.sock");
    start_session(&socket_path, "cat", &[]);

    // Attach over the raw protocol with a resize, keeping the
    // connection open, so the restore on disconnect is observable
    let mut stream = UnixStream::connect(&socket_path).expect("Failed to connect");
    let request = r#"{"type":"TERMINAL","term":"xterm-256color","cols":100,"rows":30}"#;
    stream.write_all(request.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    assert!(status_ok(&line), "attach failed: {}", line);

    // Disconnect from the outside: the session size is restored and
    // the attached connection is closed
    let (ok, text) = run_client(&socket_path, &["terminal", "--disconnect"]);
    assert!(ok, "disconnect failed: {}", text);
    assert!(text.contains("Disconnected"), "unexpected output: {}", text);
    drop(reader);
    drop(stream);
    wait_for_size(&socket_path, "80x24", Duration::from_secs(5));

    // A second disconnect reports that nothing was attached
    let (ok, text) = run_client(&socket_path, &["terminal", "--disconnect"]);
    assert!(ok, "disconnect failed: {}", text);
    assert!(text.contains("No terminal was attached"), "unexpected output: {}", text);

    // The session survived; a new attach works
    let mut child = spawn_terminal_client(&socket_path, &[], "xterm-256color");
    let (_, stdin) = client_until_marker(
        &mut child,
        b"again\n",
        "again",
        Duration::from_secs(10),
    );
    drop(stdin);
    let status = child.wait().expect("client wait failed");
    assert!(status.success(), "re-attach after disconnect failed");

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

#[test]
fn test_terminal_exits_with_process() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("exits.sock");
    start_session(&socket_path, "sleep 1; echo finished", &[]);

    // Attach with stdin held open: when the session's process exits,
    // the client must exit on its own instead of hanging
    let mut child = spawn_terminal_client(&socket_path, &[], "xterm-256color");
    let (stdout, _stdin) = client_until_marker(
        &mut child,
        b"",
        "finished",
        Duration::from_secs(15),
    );
    assert!(stdout.contains("finished"), "no output: {:?}", stdout);

    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match child.try_wait().expect("try_wait failed") {
            Some(status) => {
                assert!(status.success(), "client failed");
                break;
            }
            None => {}
        }
        assert!(
            std::time::Instant::now() < deadline,
            "client did not exit after the process exited"
        );
        thread::sleep(Duration::from_millis(100));
    }

    // The session is dead too
    let (_, text) = run_client(&socket_path, &["status"]);
    assert!(text.contains("Exit code:"), "session still running: {}", text);

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

#[test]
fn test_terminal_after_exit_acts_like_output() {
    let temp_dir = TempDir::new().expect("Failed to create temp dir");
    let socket_path = temp_dir.path().join("after.sock");
    start_session(&socket_path, "echo done", &[]);

    // Wait for the session's process to exit
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    loop {
        let (_, text) = run_client(&socket_path, &["status"]);
        if text.contains("Exit code:") {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "session never exited: {}",
            text
        );
        thread::sleep(Duration::from_millis(100));
    }

    // Attaching after the exit shows the final screen and exits,
    // like the output command
    let output = ProcessCommand::new(interminai_client_bin())
        .arg("terminal")
        .arg("--socket")
        .arg(socket_path.to_str().unwrap())
        .env("TERM", "dumb") // no TERM check on an exited session
        .stdin(Stdio::null())
        .output()
        .expect("client failed to run");
    assert!(
        output.status.success(),
        "client failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("done"),
        "final screen not shown: stdout={:?} stderr={:?}",
        stdout,
        String::from_utf8_lossy(&output.stderr)
    );

    let (ok, _) = run_client(&socket_path, &["stop"]);
    assert!(ok);
}

fn stdin_write_and_close(child: &mut std::process::Child, data: &[u8]) {
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(data).unwrap();
}
