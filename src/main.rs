// 🌀 an Interactive Terminal for AI (interminai)
//
// Author: Michael S. Tsirkin <mst@kernel.org>
//
// A PTY-based tool for interacting with terminal applications (Rust version).

mod terminal;
mod custom_screen;
mod alacritty_backend;
mod query_filter;

use clap::{Parser as ClapParser, Subcommand};
use anyhow::{Result, Context, bail};
use std::process::{Command as ProcessCommand};
use std::os::unix::process::CommandExt;
use tempfile::Builder;
use serde::{Deserialize, Serialize};
use std::os::unix::net::{UnixListener, UnixStream};
use std::io::{BufRead, BufReader, Write, Read};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;
use nix::pty::{openpty, Winsize};
use nix::unistd::{setsid, Pid};
use nix::sys::wait::{waitpid, WaitStatus, WaitPidFlag};
use nix::sys::signal::{kill, Signal};
use nix::sys::termios::{tcgetattr, LocalFlags, InputFlags, OutputFlags, SpecialCharacterIndices};
use std::os::fd::{AsRawFd, OwnedFd};
use std::fs;
use std::path::Path;
use unicode_width::UnicodeWidthChar;
use std::sync::atomic::{AtomicBool, Ordering};

use terminal::TerminalEmulator;

/// Terminal emulator backend
#[derive(Clone, Copy, Debug, Default, clap::ValueEnum)]
pub enum Emulator {
    /// Full xterm-256color terminal emulation (alacritty backend)
    #[default]
    Xterm,
    /// Basic ANSI terminal emulation (custom backend)
    Custom,
}

#[derive(ClapParser)]
#[command(name = "interminai")]
#[command(about = "🌀 an Interactive Terminal for AI", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Start a new interactive terminal session
    Start {
        /// Unix socket path (auto-generated if not specified)
        #[arg(long)]
        socket: Option<String>,

        /// Terminal size (e.g., 80x24)
        #[arg(long, default_value = "80x24")]
        size: String,

        /// Terminal emulator backend (xterm or custom)
        #[arg(long, value_enum, default_value = "xterm")]
        emulator: Emulator,

        /// Run in foreground (for debugging/testing, default: daemon mode)
        #[arg(long)]
        no_daemon: bool,

        /// Dump all raw PTY output to this file (for debugging)
        #[arg(long)]
        pty_dump: Option<String>,

        /// Scrollback buffer capacity in lines (default: 10000)
        #[arg(long, default_value = "10000")]
        scrollback: usize,

        /// Command to run
        #[arg(required = true, last = true)]
        command: Vec<String>,

        /// TERM value for the session (default depends on emulator:
        /// xterm-256color for xterm, ansi for custom)
        #[arg(long)]
        term: Option<String>,
    },

    /// Send input to running session
    Input {
        /// Unix socket path (required)
        #[arg(long, required = true)]
        socket: String,

        /// Input text with escape sequences (alternative to stdin)
        /// Supports: \n \r \t \a \b \f \v \\ \e \xHH
        #[arg(long)]
        text: Option<String>,

        /// Read password from terminal with echo disabled
        /// Automatically appends \r (Enter) after input
        #[arg(long)]
        password: bool,
    },

    /// Get screen output from running session
    Output {
        /// Unix socket path (required)
        #[arg(long, required = true)]
        socket: String,

        /// Enable color output (default)
        #[arg(long)]
        color: bool,

        /// Disable color output (plain text, useful for grep/head)
        #[arg(long)]
        no_color: bool,

        /// Number all output lines (zero-padded, 1-based)
        #[arg(short = 'n', long = "number")]
        number: bool,

        /// Cursor display mode (none, inverse, print, both)
        #[arg(long, default_value = "none")]
        cursor: String,

        /// Start output from this line (negative=scrollback, positive=screen, 0=boundary, "-"=all scrollback)
        #[arg(long, allow_hyphen_values = true)]
        from: Option<String>,

        /// End output at this line (negative=scrollback, positive=screen, 0=boundary)
        #[arg(long, allow_hyphen_values = true)]
        to: Option<i64>,
    },

    /// Stop running session
    Stop {
        /// Unix socket path (required)
        #[arg(long, required = true)]
        socket: String,
    },

    /// Get session status
    Status {
        /// Unix socket path (required)
        #[arg(long, required = true)]
        socket: String,

        /// Quiet mode: just exit status (0 if running, 1 if exited)
        #[arg(long)]
        quiet: bool,
    },

    /// Wait until session exits or activity occurs
    Wait {
        /// Unix socket path (required)
        #[arg(long, required = true)]
        socket: String,

        /// Quiet mode: wait for exit only, print exit code
        #[arg(long)]
        quiet: bool,

        /// Wait until content of this line number changes (1-based)
        #[arg(long = "line", value_name = "LINE")]
        line: Option<usize>,

        /// With --line: wait until line does NOT contain this pattern
        #[arg(long = "not-contains", value_name = "PATTERN")]
        not_contains: Option<String>,

        /// With --line: wait until line contains this pattern
        #[arg(long = "contains", value_name = "PATTERN")]
        contains: Option<String>,
    },

    /// Send signal to running process
    Kill {
        /// Unix socket path (required)
        #[arg(long, required = true)]
        socket: String,

        /// Signal to send (named like SIGTERM, SIGKILL, SIGINT or numeric like 9, 15, 2)
        #[arg(long, default_value = "SIGTERM")]
        signal: String,
    },

    /// Resize the terminal
    Resize {
        /// Unix socket path (required)
        #[arg(long, required = true)]
        socket: String,

        /// New terminal size (e.g., 120x40)
        #[arg(long)]
        size: String,
    },

    /// Show unhandled escape sequences (for debugging)
    Debug {
        /// Unix socket path (required)
        #[arg(long, required = true)]
        socket: String,

        /// Clear the buffer after reading
        #[arg(long)]
        clear: bool,
    },

    /// Attach a human terminal to the session
    Terminal {
        /// Unix socket path (required)
        #[arg(long, required = true)]
        socket: String,

        /// Watch only: do not forward input to the session
        #[arg(long)]
        ro: bool,

        /// Do not resize the session to this terminal's size
        #[arg(long)]
        no_resize: bool,

        /// Skip the client TERM capability check
        #[arg(long)]
        ignore_term: bool,

        /// Keep the terminal size after detaching (do not restore on disconnect)
        #[arg(long)]
        keep_size: bool,

        /// Let this terminal answer capability queries (DA, DSR, ...)
        /// instead of interminai
        #[arg(long)]
        passthrough: bool,

        /// Disconnect the currently attached terminal
        #[arg(long)]
        disconnect: bool,
    },
}

// Protocol messages
#[derive(Deserialize)]
struct Request {
    #[serde(rename = "type")]
    req_type: String,
    #[serde(flatten)]
    data: serde_json::Value,
}

#[derive(Serialize, Deserialize)]
struct Response {
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Response {
    fn ok(data: serde_json::Value) -> Self {
        Response {
            status: "ok".to_string(),
            data: Some(data),
            error: None,
        }
    }

    fn error(msg: String) -> Self {
        Response {
            status: "error".to_string(),
            data: None,
            error: Some(msg),
        }
    }
}

// Terminal emulator factory
fn create_terminal(rows: usize, cols: usize, emulator: Emulator, scrollback: usize) -> Box<dyn TerminalEmulator> {
    match emulator {
        Emulator::Xterm => Box::new(alacritty_backend::AlacrittyTerminal::new(rows, cols, scrollback)),
        Emulator::Custom => Box::new(custom_screen::CustomScreen::new_with_scrollback(rows, cols, scrollback)),
    }
}

/// An attached human terminal (see TERMINAL command)
struct Attachment {
    /// Write half of the client connection, used by the PTY reader
    /// thread to forward raw output. Non-blocking: output is dropped
    /// when the client cannot keep up.
    writer: UnixStream,
    /// Session size to restore on detach
    restore: Option<(u16, u16)>,
    /// Do not restore the size on detach
    keep_size: bool,
    /// Client terminal answers capability queries itself; the daemon
    /// suppresses its own responses and forwards queries untouched
    passthrough: bool,
    /// Drops answered capability queries from forwarded output so the
    /// daemon stays the answerer. None in passthrough mode.
    filter: Option<query_filter::QueryScanner>,
}

struct DaemonState {
    master_fd: OwnedFd,
    child_pid: Pid,
    terminal: Box<dyn TerminalEmulator>,
    exit_code: Option<i32>,
    socket_path: String,
    socket_was_auto_generated: bool,
    should_shutdown: bool,
    pty_dump: Option<std::fs::File>,
    /// Activity flag: set when PTY output is received
    activity: bool,
    /// TERM of the terminal the session emulates
    session_term: String,
    /// Which capability queries the backend answers (for the attach filter)
    query_set: query_filter::QuerySet,
    /// Currently attached human terminal, if any
    attachment: Option<Attachment>,
}

impl DaemonState {
    fn check_child_status(&mut self) {
        if self.exit_code.is_some() {
            return;
        }

        match waitpid(self.child_pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::Exited(_, code)) => {
                self.exit_code = Some(code);
            }
            Ok(WaitStatus::Signaled(_, sig, _)) => {
                self.exit_code = Some(128 + sig as i32);
            }
            _ => {}
        }
    }

    fn read_pty_output(&mut self) {
        let mut buf = [0u8; 4096];
        loop {
            match nix::unistd::read(self.master_fd.as_raw_fd(), &mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    // Any output from PTY is activity
                    self.activity = true;
                    // Dump raw bytes if pty_dump is enabled
                    if let Some(ref mut dump) = self.pty_dump {
                        let _ = dump.write_all(&buf[..n]);
                    }
                    self.terminal.process_bytes(&buf[..n]);
                    // Forward raw output to an attached human terminal.
                    // Queries the daemon answers are filtered out so the
                    // attached terminal does not answer them as well.
                    // The writer is non-blocking; drop output if the
                    // client cannot keep up.
                    if let Some(ref mut att) = self.attachment {
                        let data: Vec<u8> = if let Some(ref mut filter) = att.filter {
                            filter.scan(&buf[..n])
                        } else {
                            buf[..n].to_vec()
                        };
                        let _ = (&att.writer).write(&data);
                    }
                }
                Err(_) => break,
            }
        }

        // Send any pending responses back to the PTY (e.g., cursor position reports).
        // In passthrough mode the attached client's terminal answers
        // queries instead, so drain without sending to avoid double responses.
        let passthrough = self.attachment.as_ref()
            .map(|att| att.passthrough)
            .unwrap_or(false);
        let responses = self.terminal.take_pending_responses();
        if !passthrough {
            for response in responses {
                let _ = nix::unistd::write(self.master_fd.as_raw_fd(), &response);
            }
        }
    }

}

fn parse_terminal_size(size: &str) -> Result<(u16, u16)> {
    let parts: Vec<&str> = size.split('x').collect();
    if parts.len() != 2 {
        bail!("Invalid size format, expected WxH like 80x24");
    }
    let cols = parts[0].parse::<u16>().context("Invalid columns")?;
    let rows = parts[1].parse::<u16>().context("Invalid rows")?;
    Ok((cols, rows))
}

/// Unescape C-style escape sequences in a string.
/// Supports: \n \r \t \a \b \f \v \\ \e \xHH
fn unescape(s: &str) -> Result<String> {
    let mut result = String::new();
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => result.push('\n'),
                Some('r') => result.push('\r'),
                Some('t') => result.push('\t'),
                Some('a') => result.push('\x07'),  // bell
                Some('b') => result.push('\x08'),  // backspace
                Some('f') => result.push('\x0C'),  // form feed (Ctrl+L)
                Some('v') => result.push('\x0B'),  // vertical tab
                Some('\\') => result.push('\\'),
                Some('e') | Some('E') => result.push('\x1B'),  // ESC
                Some('x') => {
                    // Parse two hex digits
                    let h1 = chars.next().ok_or_else(|| anyhow::anyhow!("incomplete \\x escape"))?;
                    let h2 = chars.next().ok_or_else(|| anyhow::anyhow!("incomplete \\x escape"))?;
                    let hex_str: String = [h1, h2].iter().collect();
                    let byte = u8::from_str_radix(&hex_str, 16)
                        .context(format!("invalid hex escape: \\x{}", hex_str))?;
                    result.push(byte as char);
                }
                Some(other) => {
                    // Unknown escape - keep as-is
                    result.push('\\');
                    result.push(other);
                }
                None => result.push('\\'),
            }
        } else {
            result.push(c);
        }
    }

    Ok(result)
}

fn parse_signal(sig: &str) -> Result<Signal> {
    // Try parsing as number first
    if let Ok(num) = sig.parse::<i32>() {
        return Signal::try_from(num).context("Invalid signal number");
    }

    // Parse named signals
    let sig_upper = sig.to_uppercase();
    let sig_name = if sig_upper.starts_with("SIG") {
        sig_upper.as_str()
    } else {
        // Add SIG prefix if not present
        return parse_signal(&format!("SIG{}", sig));
    };

    match sig_name {
        "SIGHUP" => Ok(Signal::SIGHUP),
        "SIGINT" => Ok(Signal::SIGINT),
        "SIGQUIT" => Ok(Signal::SIGQUIT),
        "SIGKILL" => Ok(Signal::SIGKILL),
        "SIGTERM" => Ok(Signal::SIGTERM),
        "SIGUSR1" => Ok(Signal::SIGUSR1),
        "SIGUSR2" => Ok(Signal::SIGUSR2),
        _ => bail!("Unknown signal: {}", sig),
    }
}

fn auto_generate_socket_path() -> Result<String> {
    // Create a temporary directory with proper prefix
    let temp_dir = Builder::new()
        .prefix("interminai-")
        .tempdir()?;

    // Get the path and keep it persistent (leak the TempDir)
    let socket_path = temp_dir.path().join("socket").to_string_lossy().to_string();

    // Leak the temp dir so it doesn't get deleted
    std::mem::forget(temp_dir);

    Ok(socket_path)
}

fn cmd_start(socket: Option<String>, size: String, emulator: Emulator, daemon: bool, pty_dump: Option<String>, scrollback: usize, term: Option<String>, command: Vec<String>) -> Result<()> {
    let socket_was_auto_generated = socket.is_none();
    let socket_path = match socket {
        Some(path) => path,
        None => auto_generate_socket_path()?,
    };

    let (cols, rows) = parse_terminal_size(&size)?;
    let session_term = term.unwrap_or_else(|| default_session_term(emulator).to_string());

    // Bind before anything is reported or forked: clients connecting
    // right after start returns would otherwise race with the daemon
    // binding the socket
    let _ = fs::remove_file(&socket_path); // Clean up if exists
    let listener = UnixListener::bind(&socket_path)?;

    if !daemon {
        // Run in foreground (default for now)
        println!("Socket: {}", socket_path);
        println!("PID: {}", std::process::id());
        println!("Auto-generated: {}", socket_was_auto_generated);

        return run_daemon(listener, socket_path, socket_was_auto_generated, rows, cols, emulator, pty_dump, scrollback, session_term, command);
    }

    // Double-fork to properly daemonize
    // Use fork crate which provides a safe wrapper around libc::fork()
    use fork::{fork as safe_fork, Fork};

    match safe_fork() {
        Ok(Fork::Parent(child)) => {
            // Parent process: wait for intermediate child to exit (avoid zombie)
            use nix::sys::wait::waitpid;
            use nix::unistd::Pid;
            let _ = waitpid(Pid::from_raw(child), None);

            // The intermediate child has printed the grandchild PID to stdout
            // Now print the rest of the info
            println!("Socket: {}", socket_path);
            println!("Auto-generated: {}", socket_was_auto_generated);
            Ok(())
        }
        Ok(Fork::Child) => {
            // Intermediate child: fork again, print grandchild PID, and exit
            match safe_fork() {
                Ok(Fork::Parent(grandchild_pid)) => {
                    // Intermediate parent: print grandchild PID to stdout and exit
                    println!("PID: {}", grandchild_pid);
                    std::process::exit(0);
                }
                Ok(Fork::Child) => {
                    // Grandchild: become daemon
                    setsid().expect("Failed to create new session");

                    // Redirect stdin/stdout/stderr to /dev/null (standard daemon behavior)
                    // Note: Programs running in the PTY are unaffected - they get their own
                    // stdin/stdout/stderr connected to the PTY slave
                    use std::fs::OpenOptions;
                    use std::os::unix::io::AsRawFd;
                    use nix::unistd::dup2;

                    // Open /dev/null - use std::fs for safe file opening
                    match OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open("/dev/null")
                    {
                        Ok(devnull) => {
                            let devnull_fd = devnull.as_raw_fd();

                            // Redirect stdin/stdout/stderr to /dev/null using safe dup2 wrapper
                            // dup2 handles both open and closed fds - it closes them first if needed
                            let _ = dup2(devnull_fd, 0);
                            let _ = dup2(devnull_fd, 1);
                            let _ = dup2(devnull_fd, 2);

                            // devnull will be automatically closed when it goes out of scope
                        }
                        Err(_) => {
                            // If we can't open /dev/null, continue anyway
                            // The daemon will just have closed fds
                        }
                    }

                    // Run daemon
                    if let Err(e) = run_daemon(listener, socket_path, socket_was_auto_generated, rows, cols, emulator, pty_dump, scrollback, session_term.clone(), command) {
                        // Daemon errors go to /dev/null in daemon mode, which is fine
                        eprintln!("Daemon error: {}", e);
                        std::process::exit(1);
                    }
                    std::process::exit(0);
                }
                Err(e) => {
                    eprintln!("Second fork failed: {}", e);
                    std::process::exit(1);
                }
            }
        }
        Err(e) => {
            bail!("Failed to fork: {}", e)
        }
    }
}

fn run_daemon(listener: UnixListener, socket_path: String, socket_was_auto_generated: bool, rows: u16, cols: u16, emulator: Emulator, pty_dump: Option<String>, scrollback: usize, session_term: String, command: Vec<String>) -> Result<()> {
    // Create PTY
    let winsize = Winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };

    let pty = openpty(Some(&winsize), None)?;

    // Fork to spawn child in PTY
    // Use fork crate which provides a safe wrapper around libc::fork()
    use fork::{fork as safe_fork, Fork};

    match safe_fork() {
        Ok(Fork::Parent(child)) => {
            // Close slave side in parent by dropping it (not using close() to avoid double-close)
            drop(pty.slave);

            // Set master to non-blocking
            // Use nix's safe fcntl wrapper (requires 'fs' feature)
            use nix::fcntl::{fcntl, FcntlArg, OFlag};

            let flags = fcntl(pty.master.as_raw_fd(), FcntlArg::F_GETFL)
                .context("Failed to get PTY flags")?;
            let mut oflags = OFlag::from_bits_truncate(flags);
            oflags.insert(OFlag::O_NONBLOCK);
            fcntl(pty.master.as_raw_fd(), FcntlArg::F_SETFL(oflags))
                .context("Failed to set PTY non-blocking")?;

            // Open PTY dump file if specified
            let pty_dump_file = match &pty_dump {
                Some(path) => Some(std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .context("Failed to open PTY dump file")?),
                None => None,
            };

            // Create state
            let state = Arc::new(Mutex::new(DaemonState {
                master_fd: pty.master,
                child_pid: Pid::from_raw(child),
                terminal: create_terminal(rows as usize, cols as usize, emulator, scrollback),
                exit_code: None,
                socket_path: socket_path.clone(),
                socket_was_auto_generated,
                should_shutdown: false,
                pty_dump: pty_dump_file,
                activity: false,
                session_term,
                query_set: match emulator {
                    Emulator::Xterm => query_filter::QuerySet::Xterm,
                    Emulator::Custom => query_filter::QuerySet::Custom,
                },
                attachment: None,
            }));

            // Start PTY reader thread - use poll() for efficient event-driven I/O
            let state_clone = state.clone();
            // Dup the fd so the thread owns its own copy for polling
            let poll_fd = rustix::io::dup(&state.lock().unwrap().master_fd)?;
            thread::spawn(move || {
                use rustix::event::{poll, PollFd, PollFlags};
                let mut pty_closed = false;
                loop {
                    if pty_closed {
                        // PTY closed but child may still be running - poll child status only
                        let mut state = state_clone.lock().unwrap();
                        state.check_child_status();
                        if state.exit_code.is_some() {
                            break;
                        }
                        drop(state);
                        thread::sleep(Duration::from_millis(100));
                        continue;
                    }

                    // Wait for PTY events using poll()
                    let mut poll_fds = [PollFd::new(&poll_fd, PollFlags::IN | PollFlags::HUP)];
                    if poll(&mut poll_fds, None).is_err() {
                        break;
                    }

                    let mut state = state_clone.lock().unwrap();
                    let revents = poll_fds[0].revents();
                    if revents.contains(PollFlags::IN) {
                        state.read_pty_output();
                    }
                    if revents.intersects(PollFlags::HUP | PollFlags::ERR) {
                        state.read_pty_output();
                        pty_closed = true;
                    }
                    state.check_child_status();
                    if state.exit_code.is_some() {
                        break;
                    }
                }

                // Process exited: drop any attached terminal so the
                // human's client exits instead of staring at a dead session
                let mut state = state_clone.lock().unwrap();
                detach_attachment(&mut state);
            });

            // The listener was bound by cmd_start before forking
            listener.set_nonblocking(true)?;

            // Accept connections
            loop {
                // Check if we should exit
                {
                    let state_locked = state.lock().unwrap();
                    if state_locked.should_shutdown {
                        break;
                    }
                }

                match listener.accept() {
                    Ok((stream, _)) => {
                        // Process commands sequentially - no parallelism
                        if let Err(e) = handle_client(stream, state.clone()) {
                            eprintln!("Client handler error: {}", e);
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        // No connection available, sleep and try again
                        thread::sleep(Duration::from_millis(50));
                    }
                    Err(e) => {
                        eprintln!("Connection error: {}", e);
                    }
                }
            }

            // Give time for final requests to complete
            thread::sleep(Duration::from_millis(200));

            // Cleanup
            let state_locked = state.lock().unwrap();
            if state_locked.socket_was_auto_generated {
                let _ = fs::remove_file(&state_locked.socket_path);
                // Also remove the parent directory (the temp dir)
                if let Some(parent) = Path::new(&state_locked.socket_path).parent() {
                    let _ = fs::remove_dir(parent);
                }
            }

            Ok(())
        }
        Ok(Fork::Child) => {
            // Close master side in child by dropping it
            drop(pty.master);

            // Create new session - this makes the child a session leader
            // This is required for the PTY slave to become the controlling terminal
            setsid().context("Failed to create new session")?;

            // Redirect stdin/stdout/stderr to slave using nix
            use nix::unistd::dup2;
            let slave_fd = pty.slave.as_raw_fd();
            dup2(slave_fd, 0).context("Failed to dup2 stdin")?;
            dup2(slave_fd, 1).context("Failed to dup2 stdout")?;
            dup2(slave_fd, 2).context("Failed to dup2 stderr")?;

            // Make the PTY slave the controlling terminal for this session
            // TIOCSCTTY = "set controlling tty" - this must be done AFTER setsid()
            // and AFTER making stdin/stdout/stderr point to the slave
            if let Err(e) = rustix::process::ioctl_tiocsctty(&pty.slave) {
                // Non-fatal - continue anyway
                eprintln!("Warning: Failed to set controlling terminal: {}", e);
            }

            // Drop slave after dup2 (automatically closes it)
            drop(pty.slave);

            // Set TERM for the session (from --term, or emulator default)
            std::env::set_var("TERM", &session_term);

            // Exec command
            let program = &command[0];
            let args = &command[1..];

            let _ = ProcessCommand::new(program)
                .args(args)
                .exec();

            std::process::exit(1);
        }
        Err(e) => bail!("Failed to fork for child: {}", e),
    }
}

fn handle_client(mut stream: UnixStream, state: Arc<Mutex<DaemonState>>) -> Result<()> {
    // The listener is non-blocking and accepted sockets inherit that
    // on Linux; blocking reads are what all the handlers expect.
    stream.set_nonblocking(false)?;

    // Read the request line byte by byte: a TERMINAL connection carries
    // raw pipe bytes right after the line, and a BufReader could
    // buffer past the newline and lose them.
    let mut line = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        match stream.read(&mut byte) {
            Ok(0) => {
                // EOF - client disconnected without sending complete request
                return Ok(());
            }
            Ok(_) => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        }
    }
    let line = String::from_utf8_lossy(&line).into_owned();

    let request: Request = match serde_json::from_str(&line) {
        Ok(req) => req,
        Err(e) => {
            let response = Response::error(format!("Invalid JSON: {}", e));
            write_response(&mut stream, &response)?;
            return Ok(());
        }
    };

    // TERMINAL holds the connection open as a raw pipe, so it runs in
    // its own thread and must not block the accept loop.
    if request.req_type == "TERMINAL" {
        let state_clone = state.clone();
        thread::spawn(move || {
            if let Err(e) = handle_terminal(stream, request.data, state_clone) {
                eprintln!("Terminal attach error: {}", e);
            }
        });
        return Ok(());
    }

    let response = match request.req_type.as_str() {
        "INPUT" => handle_input(request.data, &state),
        "OUTPUT" => handle_output(request.data, &state),
        "STATUS" => handle_running(request.data, &state),
        "WAIT" => handle_wait(request.data.clone(), &state, &stream),
        "KILL" => handle_kill(request.data, &state),
        "STOP" => handle_stop(&state),
        "RESIZE" => handle_resize(request.data, &state),
        "DISCONNECT" => handle_disconnect(&state),
        "DEBUG" => handle_debug(request.data, &state),
        _ => Response::error(format!("Unknown command: {}", request.req_type)),
    };

    write_response(&mut stream, &response)?;

    Ok(())
}

fn write_response(stream: &mut UnixStream, response: &Response) -> Result<()> {
    let json = serde_json::to_string(response)?;
    stream.write_all(json.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;
    Ok(())
}

fn handle_input(data: serde_json::Value, state: &Arc<Mutex<DaemonState>>) -> Response {
    let input_data = match data.get("data").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => return Response::error("Missing 'data' field".to_string()),
    };

    let state = state.lock().unwrap();

    match nix::unistd::write(state.master_fd.as_raw_fd(), input_data.as_bytes()) {
        Ok(_) => Response::ok(serde_json::json!({})),
        Err(e) => Response::error(format!("Failed to write to PTY: {}", e)),
    }
}

fn handle_output(data: serde_json::Value, state: &Arc<Mutex<DaemonState>>) -> Response {
    let format = data.get("format").and_then(|v| v.as_str()).unwrap_or("ascii");

    let mut state = state.lock().unwrap();
    state.read_pty_output();

    let (rows, cols) = state.terminal.dimensions();
    let scrollback_available = state.terminal.scrollback_lines();
    let scrollback_capacity = state.terminal.scrollback_capacity();

    // from: 0/null = boundary (screen line 1), negative = scrollback, "-" = all scrollback
    // to: null = end of screen, 0 = boundary, negative = scrollback
    let from_val = match data.get("from") {
        Some(serde_json::Value::String(s)) if s == "-" => -(scrollback_available as i64),
        Some(v) => v.as_i64().unwrap_or(0),
        None => 0,
    };
    let to_val: Option<i64> = data.get("to").and_then(|v| v.as_i64());

    let sb_lines = if from_val < 0 { (-from_val) as usize } else { 0 };

    let screen_text = match format {
        "ansi" => state.terminal.get_screen_content_ansi(),
        _ => state.terminal.get_screen_content(),
    };

    let scrollback_text = if sb_lines > 0 {
        match format {
            "ansi" => state.terminal.get_scrollback_content_ansi(sb_lines),
            _ => state.terminal.get_scrollback_content(sb_lines),
        }
    } else {
        String::new()
    };

    let combined = if scrollback_text.is_empty() {
        screen_text
    } else {
        format!("{}{}", scrollback_text, screen_text)
    };

    // Apply --to filtering if specified
    let combined = if let Some(to_val) = to_val {
        let all_lines: Vec<&str> = combined.lines().collect();
        let sb_count = all_lines.len().saturating_sub(rows);
        let end_idx = if to_val == 0 {
            sb_count.saturating_sub(1)
        } else if to_val < 0 {
            (sb_count as i64 + to_val).max(0) as usize
        } else {
            sb_count + (to_val as usize).saturating_sub(1)
        };
        let end_idx = end_idx.min(all_lines.len().saturating_sub(1));
        let mut result: String = all_lines[..=end_idx].join("\n");
        result.push('\n');
        result
    } else {
        combined
    };

    let (cursor_row, cursor_col) = state.terminal.cursor_position();

    // Compute effective from/to for response
    let effective_from = if from_val < 0 {
        -(sb_lines.min(scrollback_available) as i64)
    } else {
        from_val.max(1)
    };
    let effective_to: i64 = if let Some(tv) = to_val {
        if tv <= 0 { tv } else { tv.min(rows as i64) }
    } else {
        rows as i64
    };

    let data = serde_json::json!({
        "screen": combined,
        "cursor": {
            "row": cursor_row,
            "col": cursor_col
        },
        "size": {
            "rows": rows,
            "cols": cols
        },
        "from": effective_from,
        "to": effective_to,
        "scrollback_available": scrollback_available,
        "scrollback_capacity": scrollback_capacity
    });

    Response::ok(data)
}

fn handle_running(data: serde_json::Value, state: &Arc<Mutex<DaemonState>>) -> Response {
    let activity_mode = data.get("activity").and_then(|v| v.as_bool()).unwrap_or(false);
    let mut state = state.lock().unwrap();
    state.check_child_status();

    let running = state.exit_code.is_none();
    let (rows, cols) = state.terminal.dimensions();
    let scrollback_available = state.terminal.scrollback_lines();
    let scrollback_capacity = state.terminal.scrollback_capacity();

    if activity_mode {
        let activity = state.activity;
        state.activity = false;  // Clear the flag after reading
        let mut response = serde_json::json!({
            "running": running,
            "activity": activity,
            "size": { "rows": rows, "cols": cols },
            "scrollback_available": scrollback_available,
            "scrollback_capacity": scrollback_capacity
        });
        if let Some(exit_code) = state.exit_code {
            response["exit_code"] = serde_json::json!(exit_code);
        }
        Response::ok(response)
    } else if let Some(exit_code) = state.exit_code {
        Response::ok(serde_json::json!({
            "running": false,
            "exit_code": exit_code,
            "size": { "rows": rows, "cols": cols },
            "scrollback_available": scrollback_available,
            "scrollback_capacity": scrollback_capacity
        }))
    } else {
        Response::ok(serde_json::json!({
            "running": true,
            "size": { "rows": rows, "cols": cols },
            "scrollback_available": scrollback_available,
            "scrollback_capacity": scrollback_capacity
        }))
    }
}

fn handle_wait(data: serde_json::Value, state: &Arc<Mutex<DaemonState>>, stream: &UnixStream) -> Response {
    use rustix::net::{recv, RecvFlags};

    let activity_mode = data.get("activity").and_then(|v| v.as_bool()).unwrap_or(false);

    loop {
        // Check if client disconnected using recv with MSG_PEEK | MSG_DONTWAIT
        let mut buf = [0u8; 1];
        let flags = RecvFlags::PEEK | RecvFlags::DONTWAIT;
        match recv(stream, &mut buf, flags) {
            Ok((_, 0)) => {
                // EOF - client disconnected
                return Response::error("Client disconnected".to_string());
            }
            Ok(_) => {
                // Unexpected data from client - ignore
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // No data, client still connected - continue waiting
            }
            Err(_) => {
                // Real error - assume client disconnected
                return Response::error("Client disconnected".to_string());
            }
        }

        {
            let mut state = state.lock().unwrap();
            state.check_child_status();

            if activity_mode {
                // Activity mode: return as soon as activity or exit is detected
                // Get separate flags for PTY activity vs process exit
                let pty_activity = state.activity;
                let exited = state.exit_code.is_some();
                if pty_activity || exited {
                    // Clear the PTY activity flag
                    state.activity = false;
                    return Response::ok(serde_json::json!({
                        "activity": pty_activity,
                        "exited": exited
                    }));
                }
            } else {
                // Normal mode: wait for exit
                if let Some(exit_code) = state.exit_code {
                    return Response::ok(serde_json::json!({
                        "exit_code": exit_code
                    }));
                }
            }
        }

        thread::sleep(Duration::from_millis(100));
    }
}

fn handle_kill(data: serde_json::Value, state: &Arc<Mutex<DaemonState>>) -> Response {
    let signal_str = match data.get("signal").and_then(|v| v.as_str()) {
        Some(s) => s,
        None => return Response::error("Missing 'signal' field".to_string()),
    };

    let signal = match parse_signal(signal_str) {
        Ok(sig) => sig,
        Err(e) => return Response::error(format!("Invalid signal: {}", e)),
    };

    let state = state.lock().unwrap();

    match kill(state.child_pid, signal) {
        Ok(_) => Response::ok(serde_json::json!({
            "signal_sent": signal_str
        })),
        Err(e) => Response::error(format!("Failed to send signal: {}", e)),
    }
}

fn handle_stop(state: &Arc<Mutex<DaemonState>>) -> Response {
    let mut state = state.lock().unwrap();

    // Kill child if still running
    if state.exit_code.is_none() {
        let _ = kill(state.child_pid, Signal::SIGTERM);
    }

    // Set shutdown flag to exit daemon loop
    state.should_shutdown = true;

    Response::ok(serde_json::json!({
        "message": "Shutting down"
    }))
}

fn handle_resize(data: serde_json::Value, state: &Arc<Mutex<DaemonState>>) -> Response {
    let cols = match data.get("cols").and_then(|v| v.as_u64()) {
        Some(c) => c as u16,
        None => return Response::error("Missing 'cols' field".to_string()),
    };

    let rows = match data.get("rows").and_then(|v| v.as_u64()) {
        Some(r) => r as u16,
        None => return Response::error("Missing 'rows' field".to_string()),
    };

    let mut state = state.lock().unwrap();

    // Send TIOCSWINSZ to update terminal size using rustix's safe wrapper
    use rustix::termios::{tcsetwinsize, Winsize as RustixWinsize};

    let winsize = RustixWinsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };

    if let Err(_) = tcsetwinsize(&state.master_fd, winsize) {
        return Response::error("Failed to resize terminal".to_string());
    }

    // Update terminal emulator dimensions
    state.terminal.resize(rows as usize, cols as usize);

    Response::ok(serde_json::json!({
        "cols": cols,
        "rows": rows
    }))
}

/// Terminals known to render at least what xterm-256color emits
const RICHER_TERMS: &[&str] = &[
    "alacritty", "contour", "foot", "ghostty", "kitty", "wezterm",
    "xterm-direct", "xterm-truecolor", "tmux-256color", "screen-256color",
    "st-256color", "rxvt-unicode-256color", "vte-256color", "konsole-256color",
];

/// Check that a client terminal can render the session terminal's output
fn term_is_capable(session_term: &str, client_term: &str) -> bool {
    if client_term.is_empty() || client_term == "dumb" {
        return false;
    }
    if client_term == session_term {
        return true;
    }
    match session_term {
        "xterm-256color" => {
            client_term.ends_with("-256color")
                || client_term.ends_with("-direct")
                || client_term.ends_with("-truecolor")
                || RICHER_TERMS.contains(&client_term)
        }
        // The ansi (custom) backend emits basic sequences any real terminal renders
        "ansi" => true,
        _ => false,
    }
}

/// TERM value for a session, depending on the emulator backend
fn default_session_term(emulator: Emulator) -> &'static str {
    match emulator {
        Emulator::Xterm => "xterm-256color",
        Emulator::Custom => "ansi",
    }
}

/// Handle TERMINAL: attach a human terminal as a raw pipe to the PTY.
/// Runs on its own thread; owns the client connection until disconnect.
fn handle_terminal(mut stream: UnixStream, data: serde_json::Value, state: Arc<Mutex<DaemonState>>) -> Result<()> {
    let client_term = data.get("term").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let ignore_term = data.get("ignore_term").and_then(|v| v.as_bool()).unwrap_or(false);
    let ro = data.get("ro").and_then(|v| v.as_bool()).unwrap_or(false);
    let keep_size = data.get("keep_size").and_then(|v| v.as_bool()).unwrap_or(false);
    // By default the daemon answers capability queries and filters
    // them from the forwarded stream; passthrough hands that role to
    // the attached terminal instead
    let passthrough = data.get("passthrough").and_then(|v| v.as_bool()).unwrap_or(false);
    let cols = data.get("cols").and_then(|v| v.as_u64()).map(|c| c as u16);
    let rows = data.get("rows").and_then(|v| v.as_u64()).map(|r| r as u16);

    // Validate, resize and attach under one lock
    {
        let mut state = state.lock().unwrap();

        if state.attachment.is_some() {
            let response = Response::error("A terminal is already attached".to_string());
            write_response(&mut stream, &response)?;
            return Ok(());
        }
        if state.exit_code.is_some() {
            // Process already exited: act like output - send the final
            // screen and close, so the client shows it and exits.
            // No TERM check: nothing interactive is going on.
            // Drain first: exit status can be noticed before the final
            // output has been read from the PTY.
            state.read_pty_output();
            let (rows, cols) = state.terminal.dimensions();
            let response = Response::ok(serde_json::json!({
                "rows": rows,
                "cols": cols
            }));
            write_response(&mut stream, &response)?;
            let screen = state.terminal.get_screen_content_ansi();
            stream.write_all(screen.as_bytes())?;
            let _ = stream.flush();
            return Ok(());
        }
        if !ignore_term && !term_is_capable(&state.session_term, &client_term) {
            let response = Response::error(format!(
                "terminal TERM={} cannot render session terminal {}; set TERM accordingly or use --ignore-term",
                if client_term.is_empty() { "(unset)" } else { &client_term },
                state.session_term
            ));
            write_response(&mut stream, &response)?;
            return Ok(());
        }

        let mut restore = None;

        if let (Some(cols), Some(rows)) = (cols, rows) {
            use rustix::termios::{tcsetwinsize, Winsize as RustixWinsize};
            let (cur_rows, cur_cols) = state.terminal.dimensions();
            let winsize = RustixWinsize {
                ws_row: rows,
                ws_col: cols,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            if tcsetwinsize(&state.master_fd, winsize).is_err() {
                let response = Response::error("Failed to resize terminal".to_string());
                write_response(&mut stream, &response)?;
                return Ok(());
            }
            state.terminal.resize(rows as usize, cols as usize);
            restore = Some((cur_rows as u16, cur_cols as u16));
        }

        // Respond before creating the writer: try_clone dups the fd, and
        // file status flags (non-blocking) are shared between the two,
        // which would make the blocking response write flaky.
        let (rows, cols) = state.terminal.dimensions();
        let response = Response::ok(serde_json::json!({
            "rows": rows,
            "cols": cols
        }));
        write_response(&mut stream, &response)?;

        let writer = stream.try_clone()?;
        writer.set_nonblocking(true)?;
        let filter = if passthrough {
            None
        } else {
            Some(query_filter::QueryScanner::new(state.query_set))
        };
        state.attachment = Some(Attachment {
            writer,
            restore,
            keep_size,
            passthrough,
            filter,
        });
    }

    // Relay client input to the PTY until the client disconnects.
    // The writer dup shares file status flags with this stream, so it is
    // non-blocking: poll before each read instead of blocking in read.
    let poll_fd = rustix::io::dup(&stream)?;
    let mut buf = [0u8; 4096];
    loop {
        use rustix::event::{poll, PollFd, PollFlags};
        let mut poll_fds = [PollFd::new(&poll_fd, PollFlags::IN | PollFlags::HUP)];
        if poll(&mut poll_fds, None).is_err() {
            break;
        }
        let revents = poll_fds[0].revents();
        if revents.intersects(PollFlags::HUP | PollFlags::ERR) {
            break;
        }
        if !revents.contains(PollFlags::IN) {
            continue;
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if !ro {
                    let state = state.lock().unwrap();
                    let _ = nix::unistd::write(state.master_fd.as_raw_fd(), &buf[..n]);
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(_) => break,
        }
    }

    // Detach: drop the attachment and restore the session size
    let mut state = state.lock().unwrap();
    detach_attachment(&mut state);

    Ok(())
}

/// Drop the attached terminal and restore the session size.
/// Returns whether a terminal was detached.
fn detach_attachment(state: &mut DaemonState) -> bool {
    match state.attachment.take() {
        None => false,
        Some(att) => {
            if !att.keep_size {
                if let Some((rows, cols)) = att.restore {
                    use rustix::termios::{tcsetwinsize, Winsize as RustixWinsize};
                    let winsize = RustixWinsize {
                        ws_row: rows,
                        ws_col: cols,
                        ws_xpixel: 0,
                        ws_ypixel: 0,
                    };
                    if tcsetwinsize(&state.master_fd, winsize).is_ok() {
                        state.terminal.resize(rows as usize, cols as usize);
                    }
                }
            }
            // Shut down the connection so both sides notice: the relay
            // thread's poll sees HUP and lets go of its fd, and the
            // client sees EOF and exits. Merely dropping this dup would
            // leave the connection open through the relay thread's fd.
            let _ = att.writer.shutdown(std::net::Shutdown::Both);
            true
        }
    }
}

/// Handle DISCONNECT: drop the currently attached terminal. The
/// client sees EOF and exits; the session size is restored as on a
/// normal detach. Works over a separate connection, so it can kick
/// off a terminal that is swallowing ^C/^Z in raw mode.
fn handle_disconnect(state: &Arc<Mutex<DaemonState>>) -> Response {
    let mut state = state.lock().unwrap();
    let was_attached = detach_attachment(&mut state);
    Response::ok(serde_json::json!({ "was_attached": was_attached }))
}

fn handle_debug(data: serde_json::Value, state: &Arc<Mutex<DaemonState>>) -> Response {
    let clear = data.get("clear").and_then(|v| v.as_bool()).unwrap_or(false);

    let mut state = state.lock().unwrap();

    let entries = state.terminal.get_debug_entries();
    let dropped = state.terminal.get_debug_dropped();

    if clear {
        state.terminal.clear_debug_buffer();
    }

    // Get terminal mode info from PTY
    let termios_info = match tcgetattr(&state.master_fd) {
        Ok(termios) => {
            let iflags = termios.input_flags;
            let oflags = termios.output_flags;
            let lflags = termios.local_flags;
            let cflags = termios.control_flags;

            // Mode
            let is_canonical = lflags.contains(LocalFlags::ICANON);
            let mode = if is_canonical { "cooked" } else { "raw" };

            // Collect active flags
            let mut flags = Vec::new();
            if lflags.contains(LocalFlags::ECHO) { flags.push("ECHO"); }
            if lflags.contains(LocalFlags::ISIG) { flags.push("ISIG"); }
            if lflags.contains(LocalFlags::IEXTEN) { flags.push("IEXTEN"); }
            if iflags.contains(InputFlags::ICRNL) { flags.push("ICRNL"); }
            if iflags.contains(InputFlags::INLCR) { flags.push("INLCR"); }
            if iflags.contains(InputFlags::IGNCR) { flags.push("IGNCR"); }
            if iflags.contains(InputFlags::IXON) { flags.push("IXON"); }
            if iflags.contains(InputFlags::IXOFF) { flags.push("IXOFF"); }
            if oflags.contains(OutputFlags::OPOST) { flags.push("OPOST"); }
            if oflags.contains(OutputFlags::ONLCR) { flags.push("ONLCR"); }

            // Raw hex values
            let iflag_raw = iflags.bits();
            let oflag_raw = oflags.bits();
            let lflag_raw = lflags.bits();
            let cflag_raw = cflags.bits();

            // Control characters - decode to ^X format
            // 0 = _POSIX_VDISABLE on Linux (control character disabled)
            fn decode_cc(b: u8) -> String {
                match b {
                    0 => String::from("<disabled>"),
                    1..=26 => format!("^{}", (b'A' + b - 1) as char),
                    27 => String::from("^["),
                    28 => String::from("^\\"),
                    29 => String::from("^]"),
                    30 => String::from("^^"),
                    31 => String::from("^_"),
                    127 => String::from("^?"),
                    _ => format!("0x{:02x}", b),
                }
            }

            let c_cc = &termios.control_chars;
            let vintr = decode_cc(c_cc[SpecialCharacterIndices::VINTR as usize]);
            let veof = decode_cc(c_cc[SpecialCharacterIndices::VEOF as usize]);
            let verase = decode_cc(c_cc[SpecialCharacterIndices::VERASE as usize]);
            let vkill = decode_cc(c_cc[SpecialCharacterIndices::VKILL as usize]);
            let vsusp = decode_cc(c_cc[SpecialCharacterIndices::VSUSP as usize]);
            let vquit = decode_cc(c_cc[SpecialCharacterIndices::VQUIT as usize]);

            serde_json::json!({
                "mode": mode,
                "flags": flags,
                "hex": {
                    "iflag": format!("0x{:04x}", iflag_raw),
                    "oflag": format!("0x{:04x}", oflag_raw),
                    "lflag": format!("0x{:04x}", lflag_raw),
                    "cflag": format!("0x{:04x}", cflag_raw)
                },
                "c_cc": {
                    "VINTR": vintr,
                    "VEOF": veof,
                    "VERASE": verase,
                    "VKILL": vkill,
                    "VSUSP": vsusp,
                    "VQUIT": vquit
                }
            })
        }
        Err(e) => {
            serde_json::json!({
                "error": format!("Failed to get termios: {}", e)
            })
        }
    };

    Response::ok(serde_json::json!({
        "unhandled": entries,
        "dropped": dropped,
        "termios": termios_info
    }))
}

fn apply_cursor_inverse(screen: &str, cursor_row: usize, cursor_col: usize) -> String {
    let lines: Vec<&str> = screen.lines().collect();

    // Check if cursor_row is valid
    if cursor_row >= lines.len() {
        return screen.to_string();
    }

    let mut result = String::new();

    for (row_idx, line) in lines.iter().enumerate() {
        if row_idx == cursor_row {
            let chars: Vec<char> = line.chars().collect();

            // Check if cursor_col is valid
            if cursor_col >= chars.len() {
                result.push_str(line);
            } else {
                // Build the line with inverse video at cursor position
                for (col_idx, ch) in chars.iter().enumerate() {
                    if col_idx == cursor_col {
                        result.push_str("\x1b[7m"); // Start inverse video
                        result.push(*ch);
                        result.push_str("\x1b[27m"); // End inverse video
                    } else {
                        result.push(*ch);
                    }
                }
            }
        } else {
            result.push_str(line);
        }

        if row_idx < lines.len() - 1 {
            result.push('\n');
        }
    }

    result
}

/// Copy the prompt row, omitting unused cells but retaining any hint after the
/// input cursor. Cursor columns are terminal cells, not bytes or characters.
fn password_prompt_line(line: &str, cursor_col: usize, columns: usize) -> String {
    let line = line.trim_end_matches(' ');
    let width: usize = line.chars().map(|c| c.width().unwrap_or(0)).sum();
    let mut result = line.to_string();
    if width <= cursor_col {
        // Plain-text renderers may already have removed spaces before the cursor.
        result.push_str(&" ".repeat(cursor_col - width));
    } else {
        // A hint remains to the right. Account for wrapping on the user's terminal
        // when returning to the input position, including delayed wrap at its edge.
        let columns = columns.max(1);
        let position = |mut cells: usize| {
            let (mut row, mut col) = (0, 0);
            for ch in line.chars() {
                if cells == 0 {
                    break;
                }
                let width = ch.width().unwrap_or(0);
                if col + width > columns {
                    row += 1;
                    col = 0;
                }
                let advance = width.min(cells);
                col += advance;
                cells -= advance;
            }
            (row, col.min(columns - 1))
        };
        let (end_row, _) = position(width);
        let (cursor_row, cursor_col) = position(cursor_col);
        if end_row > cursor_row {
            result.push_str(&format!("\x1b[{}A", end_row - cursor_row));
        }
        result.push_str(&format!("\x1b[{}G", cursor_col + 1));
    }
    result
}

fn send_request(socket_path: &str, request: serde_json::Value) -> Result<Response> {
    let mut stream = UnixStream::connect(socket_path)
        .context("Failed to connect to daemon socket")?;

    let json = serde_json::to_string(&request)?;
    stream.write_all(json.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line)?;

    let response: Response = serde_json::from_str(&line)?;
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_apply_cursor_inverse_basic() {
        let screen = "Hello World\nSecond Line";
        let result = apply_cursor_inverse(screen, 0, 6);

        // Should have inverse codes around character at position 6 (the 'W')
        assert!(result.contains("\x1b[7mW\x1b[27m"), "Should wrap 'W' with inverse codes");
        assert!(result.contains("Hello"));
        assert!(result.contains("orld")); // After the wrapped W
        assert!(result.contains("Second Line"));
    }

    #[test]
    fn test_apply_cursor_inverse_first_char() {
        let screen = "Test";
        let result = apply_cursor_inverse(screen, 0, 0);

        // Should start with inverse code
        assert!(result.starts_with("\x1b[7m"));
        assert!(result.contains("\x1b[27m"));
    }

    #[test]
    fn test_apply_cursor_inverse_multiline() {
        let screen = "Line 1\nLine 2\nLine 3";
        let result = apply_cursor_inverse(screen, 1, 5);

        // Should have all lines
        assert!(result.contains("Line 1"));
        assert!(result.contains("Line ")); // Before wrapped character
        assert!(result.contains("Line 3"));

        // Should have inverse codes wrapping character at position 5 of line 1 (the '2')
        assert!(result.contains("\x1b[7m2\x1b[27m"));
    }

    #[test]
    fn test_apply_cursor_inverse_invalid_row() {
        let screen = "Only one line";
        let result = apply_cursor_inverse(screen, 5, 0);

        // Should return original screen unchanged
        assert_eq!(result, screen);
    }

    #[test]
    fn test_apply_cursor_inverse_invalid_col() {
        let screen = "Short";
        let result = apply_cursor_inverse(screen, 0, 100);

        // Should return original line (no inverse codes)
        assert!(!result.contains("\x1b[7m"));
        assert!(result.contains("Short"));
    }

    #[test]
    fn test_apply_cursor_inverse_empty_screen() {
        let screen = "";
        let result = apply_cursor_inverse(screen, 0, 0);

        // Should handle gracefully
        assert_eq!(result, screen);
    }

    #[test]
    fn test_apply_cursor_inverse_preserves_all_chars() {
        let screen = "ABCDEFGHIJKLMNOP";
        let result = apply_cursor_inverse(screen, 0, 7);

        // Strip ANSI codes
        let stripped = result
            .replace("\x1b[7m", "")
            .replace("\x1b[27m", "");

        // All characters should be preserved
        assert_eq!(stripped, screen);
    }

    #[test]
    fn test_apply_cursor_inverse_last_char() {
        let screen = "Test";
        let result = apply_cursor_inverse(screen, 0, 3);

        // Should end with inverse codes and then the 't'
        assert!(result.contains("\x1b[7mt\x1b[27m"));
    }

    #[test]
    fn test_apply_cursor_inverse_special_chars() {
        let screen = "Hello\tWorld\nNext";
        let result = apply_cursor_inverse(screen, 0, 5);

        // Should handle tab character
        assert!(result.contains("\x1b[7m\t\x1b[27m"));
        assert!(result.contains("Hello"));
        assert!(result.contains("World"));
    }
}

/// Set when the terminal is resized (SIGWINCH) during a terminal attach
static RESIZE_PENDING: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_winch(_: libc::c_int) {
    RESIZE_PENDING.store(true, Ordering::SeqCst);
}

/// Restores the terminal settings on drop, including on early return
struct TermiosGuard {
    saved: Option<nix::sys::termios::Termios>,
}

impl Drop for TermiosGuard {
    fn drop(&mut self) {
        if let Some(saved) = &self.saved {
            let _ = nix::sys::termios::tcsetattr(
                &std::io::stdin(),
                nix::sys::termios::SetArg::TCSAFLUSH,
                saved,
            );
        }
    }
}

/// Attach a human terminal to a session: after the handshake the
/// connection is a raw pipe, stdin goes to the PTY, PTY output to stdout.
/// Without a tty on stdin, runs as a plain pipe relay (no raw mode, no resize).
fn cmd_terminal(socket: String, ro: bool, no_resize: bool, ignore_term: bool, keep_size: bool, passthrough: bool, disconnect: bool) -> Result<()> {
    // Kick off an already-attached terminal (e.g. one swallowing ^C in
    // raw mode) instead of attaching a new one
    if disconnect {
        let response = send_request(&socket, serde_json::json!({ "type": "DISCONNECT" }))?;
        if response.status == "error" {
            eprintln!("Error: {}", response.error.unwrap_or_default());
            std::process::exit(1);
        }
        let was_attached = response.data
            .and_then(|d| d.get("was_attached").and_then(|v| v.as_bool()))
            .unwrap_or(false);
        if was_attached {
            println!("Disconnected");
        } else {
            println!("No terminal was attached");
        }
        return Ok(());
    }

    let is_tty = unsafe { libc::isatty(libc::STDIN_FILENO) } == 1;

    let mut guard = TermiosGuard { saved: None };
    let (cols, rows) = if is_tty {
        // Raw mode: pass keystrokes through verbatim
        use nix::sys::termios::{tcgetattr, tcsetattr, cfmakeraw, SetArg};
        let orig = tcgetattr(&std::io::stdin())?;
        let mut raw = orig.clone();
        cfmakeraw(&mut raw);
        tcsetattr(&std::io::stdin(), SetArg::TCSAFLUSH, &raw)?;
        guard.saved = Some(orig);

        let size = rustix::termios::tcgetwinsize(std::io::stdin())?;
        (Some(size.ws_col), Some(size.ws_row))

    } else {
        (None, None)
    };

    // Follow live resizes: SIGWINCH marks a flag; the stdin loop below
    // checks it and forwards the new size to the session. The handler
    // is installed without SA_RESTART so a blocked stdin read returns
    // EINTR and the loop gets a chance to run.
    if is_tty {
        unsafe {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = handle_winch as *const () as libc::sighandler_t;
            sa.sa_flags = 0;
            libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
        }
    }
    let socket_for_resize = socket.clone();
    let send_resize = move || {
        if let Ok(size) = rustix::termios::tcgetwinsize(std::io::stdin()) {
            let request = serde_json::json!({
                "type": "RESIZE",
                "cols": size.ws_col,
                "rows": size.ws_row
            });
            let _ = send_request(&socket_for_resize, request);
        }
    };

    let term = std::env::var("TERM").unwrap_or_default();

    let mut request = serde_json::json!({
        "type": "TERMINAL",
        "term": term,
        "ro": ro,
        "ignore_term": ignore_term,
        "keep_size": keep_size,
        "passthrough": passthrough,
    });
    if !no_resize {
        if let (Some(c), Some(r)) = (cols, rows) {
            request["cols"] = serde_json::json!(c);
            request["rows"] = serde_json::json!(r);
        }
    }

    let mut stream = UnixStream::connect(&socket)
        .context("Failed to connect to daemon socket")?;
    let json = serde_json::to_string(&request)?;
    stream.write_all(json.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    // Read the response line byte by byte; after it the connection is a raw pipe
    let mut line = Vec::new();
    loop {
        let mut byte = [0u8; 1];
        match stream.read(&mut byte) {
            Ok(0) => bail!("Daemon closed the connection"),
            Ok(_) => {
                line.push(byte[0]);
                if byte[0] == b'\n' {
                    break;
                }
            }
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(anyhow::Error::new(e).context("Failed to read daemon response")),
        }
    }
    let response: Response = serde_json::from_str(&String::from_utf8_lossy(&line))?;
    if response.status == "error" {
        bail!("{}", response.error.unwrap_or_default());
    }

    // Single relay loop, polling both directions so the client exits
    // no matter which side closes first: stdin EOF ends the input half
    // (and the daemon then detaches and closes the connection), while
    // the daemon closing - the process exited, or a DISCONNECT - ends
    // the client right away.
    use rustix::event::{poll, PollFd, PollFlags};
    let stdin_fd = unsafe { std::os::fd::BorrowedFd::borrow_raw(libc::STDIN_FILENO) };
    // A dup of the socket fd for polling, so the borrows do not overlap
    // the read/write calls on the stream itself
    let poll_fd = rustix::io::dup(&stream)?;
    let mut stdin_open = true;
    let mut buf_in = [0u8; 4096];
    let mut buf_out = [0u8; 4096];
    loop {
        // A resize may arrive while poll was interrupted (EINTR) or
        // while data was streaming; check every iteration
        if is_tty && RESIZE_PENDING.swap(false, Ordering::SeqCst) {
            send_resize();
        }

        // stdin is only polled while open: a pipe whose writer closed
        // reports POLLHUP unconditionally, even with no events
        // requested, which would busy-loop
        let mut fds = Vec::with_capacity(2);
        if stdin_open {
            fds.push(PollFd::new(&stdin_fd, PollFlags::IN));
        }
        fds.push(PollFd::new(&poll_fd, PollFlags::IN | PollFlags::HUP));
        match poll(&mut fds, None) {
            Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
            Ok(_) => {}
        }
        let sock_idx = fds.len() - 1;

        // stdin -> PTY. POLLHUP alone (no POLLIN) also means EOF: the
        // kernel can report a closed pipe that way.
        if stdin_open {
            let stdin_revents = fds[0].revents();
            if stdin_revents.intersects(PollFlags::HUP | PollFlags::ERR)
                && !stdin_revents.contains(PollFlags::IN)
            {
                stdin_open = false;
                // No more input: tell the daemon, which detaches and
                // closes the connection
                let _ = stream.shutdown(std::net::Shutdown::Write);
            } else if stdin_revents.contains(PollFlags::IN) {
                match std::io::stdin().read(&mut buf_in) {
                    Ok(0) => {
                        stdin_open = false;
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                    }
                    Ok(n) => {
                        if stream.write_all(&buf_in[..n]).is_err() {
                            // The daemon closed its side (e.g. the
                            // process exited): stop forwarding input but
                            // keep draining any remaining output
                            stdin_open = false;
                        }
                        let _ = stream.flush();
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => {
                        stdin_open = false;
                        let _ = stream.shutdown(std::net::Shutdown::Write);
                    }
                }
            }
        }

        // PTY output -> stdout
        let revents = fds[sock_idx].revents();
        if revents.intersects(PollFlags::HUP | PollFlags::ERR) && !revents.contains(PollFlags::IN) {
            break;
        }
        if revents.contains(PollFlags::IN) {
            match stream.read(&mut buf_out) {
                Ok(0) => break,
                Ok(n) => {
                    let mut stdout = std::io::stdout();
                    if stdout.write_all(&buf_out[..n]).is_err() {
                        break;
                    }
                    let _ = stdout.flush();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(_) => break,
            }
        }
    }

    // TermiosGuard restores the terminal on drop
    Ok(())
}

fn main() -> Result<()> {
    // Ignore SIGPIPE to prevent panic when piping to commands like `head`
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_IGN);
    }

    let cli = Cli::parse();

    match cli.command {
        Commands::Start { socket, size, emulator, no_daemon, pty_dump, scrollback, term, command } => {
            cmd_start(socket, size, emulator, !no_daemon, pty_dump, scrollback, term, command)?;
        }
        Commands::Input { socket, text, password } => {
            // Priority: --password, --text, stdin
            let input = if password {
                let status = send_request(&socket, serde_json::json!({"type": "STATUS"}))?;
                if let Some(data) = status.data.as_ref() {
                    if data.get("running").and_then(|running| running.as_bool()) == Some(false) {
                        anyhow::bail!("Session process has exited (code {})", data["exit_code"]);
                    }
                }

                // Fetch current screen to show the password prompt from the application
                let output_request = serde_json::json!({
                    "type": "OUTPUT",
                    "format": "ascii"
                });
                let output_response = send_request(&socket, output_request)?;

                // Show generic guidance, then the cursor line and previous line for context
                eprintln!("Type your secret or password and press Enter.");
                if let Some(data) = output_response.data.as_ref() {
                    let cursor_row = data.get("cursor")
                        .and_then(|c| c.get("row"))
                        .and_then(|r| r.as_u64())
                        .unwrap_or(0) as usize;
                    let cursor_col = data.get("cursor")
                        .and_then(|c| c.get("col"))
                        .and_then(|c| c.as_u64())
                        .unwrap_or(0) as usize;
                    let columns = rustix::termios::tcgetwinsize(std::io::stderr())
                        .map(|size| size.ws_col as usize)
                        .unwrap_or(80);
                    if let Some(screen) = data.get("screen").and_then(|s| s.as_str()) {
                        let lines: Vec<&str> = screen.lines().collect();
                        // Show previous line if it exists and is non-empty
                        if cursor_row > 0 {
                            if let Some(prev_line) = lines.get(cursor_row - 1) {
                                if !prev_line.trim().is_empty() {
                                    eprintln!("{}", prev_line.trim_end_matches(' '));
                                }
                            }
                        }
                        // Show cursor line
                        if let Some(prompt_line) = lines.get(cursor_row) {
                            eprint!("{}", password_prompt_line(prompt_line, cursor_col, columns));
                            std::io::stderr().flush().ok();
                        }
                    }
                }

                // Read password with echo disabled, append \r for Enter
                let password = rpassword::read_password()
                    .context("Failed to read password (is stdin a terminal?)")?;
                format!("{}\r", password)
            } else if let Some(text_arg) = text {
                unescape(&text_arg)?
            } else {
                let mut buf = String::new();
                std::io::stdin().read_to_string(&mut buf)?;
                buf
            };

            let request = serde_json::json!({
                "type": "INPUT",
                "data": input
            });

            let mut response = send_request(&socket, request)?;
            if response.status == "error" && matches!(
                response.error.as_deref(),
                Some("Missing data field" | "string indices must be integers"
                    | "string indices must be integers, not 'str'")
            ) {
                // Older Python daemons reject flat input before writing to the PTY.
                response = send_request(&socket, serde_json::json!({
                    "type": "INPUT",
                    "data": {"data": input}
                }))?;
            }

            if response.status == "error" {
                eprintln!("Error: {}", response.error.unwrap_or_default());
                std::process::exit(1);
            }
        }
        Commands::Output { socket, color, no_color, number, cursor, from, to } => {
            let format = if no_color { "ascii" } else { "ansi" };
            let _ = color;

            let from_json = match from.as_deref() {
                None => serde_json::json!(0),
                Some("-") => serde_json::json!("-"),
                Some(s) => serde_json::json!(s.parse::<i64>().unwrap_or(0)),
            };
            let request = serde_json::json!({
                "type": "OUTPUT",
                "format": format,
                "from": from_json,
                "to": to
            });

            let response = send_request(&socket, request)?;

            if response.status == "error" {
                eprintln!("Error: {}", response.error.unwrap_or_default());
                std::process::exit(1);
            }

            if let Some(data) = response.data {
                let cursor_mode = cursor.as_str();

                if cursor_mode == "print" || cursor_mode == "both" {
                    if let (Some(cursor_row), Some(cursor_col)) = (
                        data.get("cursor").and_then(|c| c.get("row")).and_then(|v| v.as_u64()),
                        data.get("cursor").and_then(|c| c.get("col")).and_then(|v| v.as_u64())
                    ) {
                        println!("Cursor: row {}, col {}", cursor_row + 1, cursor_col + 1);
                    }
                }

                if let Some(screen) = data.get("screen").and_then(|v| v.as_str()) {
                    let eff_from = data.get("from").and_then(|v| v.as_i64()).unwrap_or(1);

                    // Apply inverse video if requested
                    let sb_count = if eff_from < 0 { (-eff_from) as usize } else { 0 };
                    let screen = if cursor_mode == "inverse" || cursor_mode == "both" {
                        if let (Some(cursor_row), Some(cursor_col)) = (
                            data.get("cursor").and_then(|c| c.get("row")).and_then(|v| v.as_u64()),
                            data.get("cursor").and_then(|c| c.get("col")).and_then(|v| v.as_u64())
                        ) {
                            apply_cursor_inverse(screen, sb_count + cursor_row as usize, cursor_col as usize)
                        } else {
                            screen.to_string()
                        }
                    } else {
                        screen.to_string()
                    };

                    if number {
                        let lines: Vec<&str> = screen.lines().collect();
                        // Line numbers from effective from value
                        // eff_from < 0: starts at eff_from, increments, skips 0
                        // eff_from > 0: starts at eff_from, increments
                        let nums: Vec<i64> = (0..lines.len()).map(|i| {
                            let n = eff_from + i as i64;
                            if eff_from < 0 && n >= 0 { n + 1 } else { n }
                        }).collect();
                        let max_abs = nums.iter().map(|n| n.unsigned_abs()).max().unwrap_or(1);
                        let width = max_abs.to_string().len();
                        for (line, num) in lines.iter().zip(nums.iter()) {
                            if *num < 0 {
                                println!("-{:0>width$}\t{}", num.unsigned_abs(), line, width = width);
                            } else {
                                println!(" {:0>width$}\t{}", num, line, width = width);
                            }
                        }
                    } else {
                        print!("{}", screen);
                    }
                }
            }
        }
        Commands::Status { socket, quiet } => {
            let request = serde_json::json!({
                "type": "STATUS",
                "activity": !quiet
            });

            let response = send_request(&socket, request)?;

            if response.status == "error" {
                eprintln!("Error: {}", response.error.unwrap_or_default());
                std::process::exit(1);
            }

            if let Some(data) = response.data {
                let running = data.get("running").and_then(|v| v.as_bool()).unwrap_or(false);

                if quiet {
                    // Quiet mode: just exit status
                    if running {
                        std::process::exit(0);
                    } else {
                        if let Some(exit_code) = data.get("exit_code") {
                            println!("{}", exit_code);
                        }
                        std::process::exit(1);
                    }
                } else {
                    // Default mode: print all status info
                    println!("Running: {}", running);
                    let has_activity = data.get("activity").and_then(|v| v.as_bool()).unwrap_or(false);
                    println!("Activity: {}", has_activity);
                    if let Some(size) = data.get("size") {
                        let rows = size.get("rows").and_then(|v| v.as_u64()).unwrap_or(0);
                        let cols = size.get("cols").and_then(|v| v.as_u64()).unwrap_or(0);
                        println!("Size: {}x{}", cols, rows);
                    }
                    let sb_avail = data.get("scrollback_available").and_then(|v| v.as_u64()).unwrap_or(0);
                    let sb_cap = data.get("scrollback_capacity").and_then(|v| v.as_u64()).unwrap_or(0);
                    println!("Scrollback: {}/{}", sb_avail, sb_cap);
                    if !running {
                        if let Some(exit_code) = data.get("exit_code") {
                            println!("Exit code: {}", exit_code);
                        }
                    }
                }
            }
        }
        Commands::Wait { socket, quiet, line, not_contains, contains } => {
            if let Some(line_num) = line {
                // --line mode: wait until specified line matches condition
                if line_num == 0 {
                    eprintln!("Error: line number must be 1 or greater (1-based)");
                    std::process::exit(1);
                }

                // Helper to get a specific line from screen
                fn get_line(socket: &str, line_num: usize) -> Result<String> {
                    let request = serde_json::json!({
                        "type": "OUTPUT",
                        "format": "ascii"
                    });
                    let response = send_request(socket, request)?;
                    if response.status == "error" {
                        bail!("Failed to get output: {}", response.error.unwrap_or_default());
                    }
                    if let Some(data) = response.data {
                        if let Some(screen) = data.get("screen").and_then(|v| v.as_str()) {
                            let lines: Vec<&str> = screen.lines().collect();
                            // line_num is 1-based, convert to 0-based index
                            let idx = line_num - 1;
                            if idx < lines.len() {
                                return Ok(lines[idx].to_string());
                            } else {
                                return Ok(String::new()); // Line doesn't exist yet
                            }
                        }
                    }
                    Ok(String::new())
                }

                // Determine wait mode based on flags
                let wait_mode = match (&not_contains, &contains) {
                    (Some(pattern), None) => ("not_contains", pattern.clone()),
                    (None, Some(pattern)) => ("contains", pattern.clone()),
                    (Some(_), Some(_)) => {
                        eprintln!("Error: --not-contains and --contains are mutually exclusive");
                        std::process::exit(1);
                    }
                    (None, None) => ("change", String::new()),
                };

                // Get initial line content (only needed for "change" mode)
                let initial_line = if wait_mode.0 == "change" {
                    get_line(&socket, line_num)?
                } else {
                    String::new()
                };

                // Check condition on current line
                let check_condition = |line: &str| -> bool {
                    match wait_mode.0 {
                        "not_contains" => !line.contains(&wait_mode.1),
                        "contains" => line.contains(&wait_mode.1),
                        "change" => line != &initial_line,
                        _ => false,
                    }
                };

                // Check if condition is already met
                let current_line = get_line(&socket, line_num)?;
                if check_condition(&current_line) {
                    println!("Condition already met on line {}", line_num);
                } else {
                    // Wait loop
                    loop {
                        // Wait for activity
                        let wait_request = serde_json::json!({
                            "type": "WAIT",
                            "activity": true
                        });
                        let wait_response = send_request(&socket, wait_request)?;

                        if wait_response.status == "error" {
                            eprintln!("Error: {}", wait_response.error.unwrap_or_default());
                            std::process::exit(1);
                        }

                        // Check if process exited
                        if let Some(data) = &wait_response.data {
                            if data.get("exited").and_then(|v| v.as_bool()).unwrap_or(false) {
                                println!("Application exited");
                                break;
                            }
                        }

                        // Check condition
                        let current_line = get_line(&socket, line_num)?;
                        if check_condition(&current_line) {
                            println!("Condition met on line {}", line_num);
                            break;
                        }
                    }
                }
            } else {
                // Original behavior: single wait
                let request = serde_json::json!({
                    "type": "WAIT",
                    "activity": !quiet
                });

                let response = send_request(&socket, request)?;

                if response.status == "error" {
                    eprintln!("Error: {}", response.error.unwrap_or_default());
                    std::process::exit(1);
                }

                if let Some(data) = response.data {
                    if quiet {
                        // Quiet mode: just print exit code
                        if let Some(exit_code) = data.get("exit_code") {
                            println!("{}", exit_code);
                        }
                    } else {
                        // Default mode: report both terminal activity and exit status
                        let has_activity = data.get("activity").and_then(|v| v.as_bool()).unwrap_or(false);
                        let has_exited = data.get("exited").and_then(|v| v.as_bool()).unwrap_or(false);
                        println!("Terminal activity: {}", if has_activity { "true" } else { "false" });
                        println!("Application exited: {}", if has_exited { "true" } else { "false" });
                    }
                }
            }
        }
        Commands::Kill { socket, signal } => {
            let request = serde_json::json!({
                "type": "KILL",
                "signal": signal
            });

            let response = send_request(&socket, request)?;

            if response.status == "error" {
                eprintln!("Error: {}", response.error.unwrap_or_default());
                std::process::exit(1);
            }
        }
        Commands::Stop { socket } => {
            let request = serde_json::json!({
                "type": "STOP"
            });

            let response = send_request(&socket, request)?;

            if response.status == "error" {
                eprintln!("Error: {}", response.error.unwrap_or_default());
                std::process::exit(1);
            }
        }

        Commands::Resize { socket, size } => {
            // Parse and validate size
            let (cols, rows) = parse_terminal_size(&size)?;

            let request = serde_json::json!({
                "type": "RESIZE",
                "cols": cols,
                "rows": rows
            });

            let response = send_request(&socket, request)?;

            if response.status == "error" {
                eprintln!("Error: {}", response.error.unwrap_or_default());
                std::process::exit(1);
            }

            println!("Terminal resized to {}x{}", cols, rows);
        }

        Commands::Terminal { socket, ro, no_resize, ignore_term, keep_size, passthrough, disconnect } => {
            if let Err(e) = cmd_terminal(socket, ro, no_resize, ignore_term, keep_size, passthrough, disconnect) {
                eprintln!("Error: {}", e);
                std::process::exit(1);
            }
        }
        Commands::Debug { socket, clear } => {
            let request = serde_json::json!({
                "type": "DEBUG",
                "clear": clear
            });

            let response = send_request(&socket, request)?;

            if response.status == "error" {
                eprintln!("Error: {}", response.error.unwrap_or_default());
                std::process::exit(1);
            }

            if let Some(data) = response.data {
                let unhandled = data.get("unhandled").and_then(|v| v.as_array());
                let dropped = data.get("dropped").and_then(|v| v.as_u64()).unwrap_or(0);

                if let Some(entries) = unhandled {
                    if entries.is_empty() {
                        println!("No unhandled escape sequences");
                    } else {
                        println!("Unhandled escape sequences:");
                        for entry in entries {
                            let seq = entry.get("sequence").and_then(|v| v.as_str()).unwrap_or("?");
                            let hex = entry.get("raw_hex").and_then(|v| v.as_str()).unwrap_or("?");
                            println!("  {} ({})", seq, hex);
                        }
                    }
                }

                if dropped > 0 {
                    println!("Dropped: {} (buffer overflow)", dropped);
                }

                // Display termios info
                if let Some(termios) = data.get("termios") {
                    if let Some(error) = termios.get("error").and_then(|v| v.as_str()) {
                        println!("Termios: {}", error);
                    } else {
                        println!("Termios:");

                        // Mode
                        let mode = termios.get("mode").and_then(|v| v.as_str()).unwrap_or("?");
                        println!("  Mode: {}", mode);

                        // Flags
                        if let Some(flags) = termios.get("flags").and_then(|v| v.as_array()) {
                            let flag_strs: Vec<&str> = flags.iter()
                                .filter_map(|v| v.as_str())
                                .collect();
                            if !flag_strs.is_empty() {
                                println!("  Flags: {}", flag_strs.join(" "));
                            }
                        }

                        // Hex values
                        if let Some(hex) = termios.get("hex") {
                            let iflag = hex.get("iflag").and_then(|v| v.as_str()).unwrap_or("?");
                            let oflag = hex.get("oflag").and_then(|v| v.as_str()).unwrap_or("?");
                            let lflag = hex.get("lflag").and_then(|v| v.as_str()).unwrap_or("?");
                            let cflag = hex.get("cflag").and_then(|v| v.as_str()).unwrap_or("?");
                            println!("  Hex: iflag={} oflag={} lflag={} cflag={}", iflag, oflag, lflag, cflag);
                        }

                        // Control characters
                        if let Some(c_cc) = termios.get("c_cc") {
                            let vintr = c_cc.get("VINTR").and_then(|v| v.as_str()).unwrap_or("?");
                            let veof = c_cc.get("VEOF").and_then(|v| v.as_str()).unwrap_or("?");
                            let verase = c_cc.get("VERASE").and_then(|v| v.as_str()).unwrap_or("?");
                            let vkill = c_cc.get("VKILL").and_then(|v| v.as_str()).unwrap_or("?");
                            let vsusp = c_cc.get("VSUSP").and_then(|v| v.as_str()).unwrap_or("?");
                            let vquit = c_cc.get("VQUIT").and_then(|v| v.as_str()).unwrap_or("?");
                            println!("  c_cc: VINTR={} VEOF={} VERASE={} VKILL={} VSUSP={} VQUIT={}",
                                vintr, veof, verase, vkill, vsusp, vquit);
                        }
                    }
                }
            }
        }
    }

    Ok(())
}
