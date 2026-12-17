# interminai Socket Protocol

## Overview

The `interminai` daemon communicates with client commands via a Unix domain socket using a simple JSON-based request-response protocol.

**Note on encoding:** JSON strings automatically escape special characters:
- Escape sequences like `\x1b` (ESC) become `\u001b` in JSON
- Newlines `\n` become `\\n`
- Rust's `serde_json` handles encoding/decoding automatically
- Application code works with raw bytes/strings, JSON library handles escaping

**Alternatives considered:**
- Binary protocol with length prefixes (more efficient but harder to debug)
- Base64 encoding (adds 33% overhead, less human-readable)
- JSON chosen for debuggability and simplicity

## Connection Model

- Client connects to Unix socket
- Client sends one JSON request (newline-terminated)
- Daemon sends one JSON response (newline-terminated)
- Connection closes after response (except for WAIT which may block)

## Request Format

All requests are JSON objects with a `type` field:

```json
{
  "type": "COMMAND_NAME",
  ... additional fields ...
}
```

## Response Format

All responses are JSON objects:

```json
{
  "status": "ok" | "error",
  "data": { ... },
  "error": "error message if status is error"
}
```

## Commands

### INPUT - Send input to process

**Request:**
```json
{
  "type": "INPUT",
  "data": "keys to send (may contain escape sequences)"
}
```

**Response:**
```json
{
  "status": "ok"
}
```

**Errors:**
- Process not running
- Failed to write to PTY

---

### OUTPUT - Get screen and scrollback content

**Request:**
```json
{
  "type": "OUTPUT",
  "format": "ascii" | "ansi",
  "from": 0,
  "to": null
}
```

**Line numbering:** Negative = scrollback, positive = screen, 0 = boundary.
Line -1 is the scrollback line closest to the screen, -N is N lines back.
Line 1 is the first screen line, line `rows` is the last.
Line 0 does not exist -- it is the boundary between scrollback and screen.

**Request fields:**
- `format`: `"ascii"` (default) or `"ansi"` for color output
- `from`: First line to include (inclusive). Default/null = 0 (boundary = screen
  line 1). Use negative values for scrollback (e.g., -100 for last 100 scrollback
  lines). Use `"-"` (string) to start from the beginning of the scrollback buffer.
- `to`: Last line to include (inclusive). Default/null = last screen line.
  Use 0 for boundary (= scrollback only, no screen). Use negative for scrollback
  subset (e.g., -1 = up to the last scrollback line).

**Response:**
```json
{
  "status": "ok",
  "data": {
    "screen": "Plain text representation of screen\nwith newlines...",
    "cursor": {
      "row": 5,
      "col": 10
    },
    "size": {
      "rows": 24,
      "cols": 80
    },
    "from": -100,
    "to": 24,
    "scrollback_available": 150,
    "scrollback_capacity": 10000
  }
}
```

**Response fields:**
- `screen`: The requested line range. With `ansi` format, includes ANSI color codes.
  When `from` is negative, scrollback lines are prepended before screen lines.
- `cursor`: Cursor position relative to the visible screen (0-indexed).
- `size`: Terminal dimensions (rows x cols).
- `from`, `to`: The effective line range returned (clamped to available bounds).
- `scrollback_available`: Lines currently in the scrollback buffer.
- `scrollback_capacity`: Maximum buffer size (set by `start --scrollback`).
---

### STATUS - Check process status

**Request:**
```json
{
  "type": "STATUS",
  "activity": false
}
```

The `activity` field is optional (default: false).

**Response (normal mode, activity=false):**
```json
{
  "status": "ok",
  "data": {
    "running": true
  }
}
```

**Response (process finished):**
```json
{
  "status": "ok",
  "data": {
    "running": false,
    "exit_code": 0
  }
}
```

**Response (activity mode, activity=true):**
```json
{
  "status": "ok",
  "data": {
    "running": true,
    "activity": true
  }
}
```

**Fields (activity mode):**
- `activity`: true if PTY output was received since last STATUS/WAIT with activity mode

The activity flag is cleared after reading.

---

### WAIT - Block until process exits or activity occurs

**Request:**
```json
{
  "type": "WAIT",
  "activity": false
}
```

The `activity` field is optional (default: false).

**Response (normal mode, activity=false):**
```json
{
  "status": "ok",
  "data": {
    "exit_code": 0
  }
}
```

**Response (activity mode, activity=true):**
```json
{
  "status": "ok",
  "data": {
    "activity": true,
    "exited": false
  }
}
```

**Fields (activity mode):**
- `activity`: true if PTY output was received (application printed something)
- `exited`: true if the child process has exited

**Notes:**
- Normal mode: blocks until the process exits
- Activity mode: returns as soon as PTY output is received OR process exits
- Connection stays open while waiting
- Returns immediately if condition already met (process exited, or activity pending)
- In activity mode, the activity flag is cleared after reading (subsequent calls block until new activity)

---

### KILL - Send signal to process

**Request:**
```json
{
  "type": "KILL",
  "signal": "SIGTERM" | "SIGKILL" | "SIGINT" | "9" | "15" | "2" | ...
}
```

**Response:**
```json
{
  "status": "ok",
  "data": {
    "signal_sent": "SIGTERM"
  }
}
```

**Errors:**
- Invalid signal name/number
- Process already dead
- Failed to send signal

---

### STOP - Shutdown daemon

**Request:**
```json
{
  "type": "STOP"
}
```

**Response:**
```json
{
  "status": "ok",
  "data": {
    "message": "Shutting down"
  }
}
```

**Notes:**
- Daemon will kill child process (if running)
- Daemon will close socket
- Daemon will exit after sending response
- If socket was auto-generated, daemon unlinks it before exit

---

### DEBUG - Get debug information

Returns unhandled escape sequences and terminal (termios) settings. Useful for
debugging rendering issues, identifying escape sequences an application uses,
and understanding terminal mode configuration.

**Request:**
```json
{
  "type": "DEBUG",
  "data": {
    "clear": false
  }
}
```

The `data` field is optional. If omitted or `clear` is false, the unhandled
sequences buffer is returned without modification. If `clear` is true, the
buffer is atomically returned and then cleared.

**Response:**
```json
{
  "status": "ok",
  "data": {
    "unhandled": [
      {"sequence": "\\e[?25l", "raw_hex": "1b5b3f32356c"},
      {"sequence": "\\e7", "raw_hex": "1b37"}
    ],
    "dropped": 5,
    "termios": {
      "mode": "cooked",
      "flags": ["ECHO", "ISIG", "ICRNL", "IXON", "OPOST", "ONLCR"],
      "hex": {
        "iflag": "0x0500",
        "oflag": "0x0005",
        "lflag": "0x8a3b",
        "cflag": "0xf00bf"
      },
      "c_cc": {
        "VINTR": "^C",
        "VEOF": "^D",
        "VERASE": "^?",
        "VKILL": "^U",
        "VSUSP": "^Z",
        "VQUIT": "^\\"
      }
    }
  }
}
```

**Fields:**
- `unhandled`: Array of unhandled escape sequences in FIFO order (oldest first)
  - `sequence`: Human-readable escape sequence (e.g., `\e[?25l`)
  - `raw_hex`: Raw bytes in hexadecimal
- `dropped`: Number of sequences dropped from the buffer due to overflow
- `termios`: Terminal settings (from `tcgetattr()`)
  - `mode`: "cooked" (canonical) or "raw" (non-canonical)
  - `flags`: Active termios flags (ECHO, ISIG, ICRNL, IXON, OPOST, ONLCR, etc.)
  - `hex`: Hex values for c_iflag, c_oflag, c_lflag, c_cflag
  - `c_cc`: Control characters in `^X` notation (e.g., `^C` = 0x03)

**Notes:**
- Buffer size is configurable via `--debug-buffer` flag to `start` (default: 10)
- Intentionally ignored sequences (like SGR/colors) are not recorded
- The `mode` field reflects ICANON: "cooked" means line-buffered input with
  editing (backspace works), "raw" means each keystroke is passed immediately
- Common flags: ECHO (echo input), ISIG (Ctrl+C sends SIGINT), ICRNL (CR→NL
  translation), OPOST/ONLCR (output processing)

---

### TERMINAL - Attach an interactive terminal for a human

Attaches a real terminal to the session. Unlike other commands, the
connection stays open after the response and becomes a raw bidirectional
pipe to the PTY: PTY output is forwarded to the client, client input is
written to the PTY. All other commands keep working while a client is
attached, over their own connections.

**Request:**
```json
{
  "type": "TERMINAL",
  "term": "xterm-256color",
  "cols": 120,
  "rows": 40,
  "ro": false,
  "ignore_term": false,
  "keep_size": false,
  "passthrough": true
}
```

**Request fields:**
- `term`: The client terminal's TERM value. The daemon checks it can
  render the session terminal's output (exact match with the session
  TERM, or a known equal-or-richer terminal). On mismatch the command
  fails with an error telling the user to set TERM or pass
  `ignore_term`. `ignore_term` (default false) skips this check.
- `cols`, `rows`: Optional. If present, the session is resized to this
  size before the pipe starts. The daemon remembers the previous size
  and restores it when the client disconnects, unless `keep_size`
  (default false) is set. A client attached to a real terminal also
  follows live resizes of its terminal, sending RESIZE requests over
  its own connections.
- `ro` (default false): Watch-only. PTY output is forwarded to the
  client, but client input is discarded.
- `passthrough` (default false): Capability query handling.
  - With `passthrough`: false (the default), the daemon answers
    queries as usual and does not forward them to the client, so the
    attached terminal never sees (and never answers) them. The set of
    filtered queries is exactly what the session's backend answers:
    the xterm backend filters DA1/DA2, DSR 5/6, DECRQM, text area
    size (CSI 18t) and OSC color queries; the custom backend filters
    DA1 and DSR 5/6. The Python xterm (pyte) backend answers only
    DSR, so it filters only DSR.
  - With `passthrough`: true, query sequences from the application
    are forwarded to the client untouched and the client's terminal
    answers them; the daemon does not send its own responses while
    attached.

**Response:**
```json
{
  "status": "ok",
  "data": {
    "rows": 40,
    "cols": 120
  }
}
```

After this line, the connection carries raw PTY bytes in both
directions, with no framing.

**Errors:**
- Another client is already attached (one attachment at a time)
- TERM check failed (not applied once the process exited)
- Client is not a terminal (no tty and no pipes) - not checked by the
  daemon; the client is expected to handle non-tty stdio as a pipe

**Notes:**
- Client disconnect (EOF on the client connection) detaches the
  session: the attachment is dropped and the previous terminal size is
  restored (unless `keep_size` was set). The session itself keeps
  running.
- When the session's process exits, the daemon drops the attachment:
  the client sees EOF and exits, so the human terminal does not hang
  on a dead session.
- Attaching after the process exited does not error: the daemon sends
  the final screen (as with `format`: "ansi") right after the response
  line and closes the connection, so the client acts like `output` and
  exits. No TERM check applies.
- While attached, OUTPUT/STATUS/RESIZE etc. still work and reflect the
  session as the attachment sees it.
- The daemon never sends anything on the pipe connection except the
  initial response line and raw PTY output.

### DISCONNECT - Detach the attached terminal

Drops a currently attached terminal from a separate connection. The
attached client sees EOF and exits; the session keeps running and its
size is restored exactly as on a normal detach (honoring the
attachment's `keep_size`). Useful to kick off a terminal that is
swallowing ^C/^Z in raw mode, or to end an attach from a script.

**Request:**
```json
{
  "type": "DISCONNECT"
}
```

**Response:**
```json
{
  "status": "ok",
  "data": {
    "was_attached": true
  }
}
```

`was_attached` is false when no terminal was attached; the command
still succeeds, so scripts need not check first.

---

## Error Handling

### Malformed Requests

If a request cannot be parsed as JSON or is missing required fields:

```json
{
  "status": "error",
  "error": "Invalid request: missing 'type' field"
}
```

### Unknown Commands

If the `type` field contains an unknown command:

```json
{
  "status": "error",
  "error": "Unknown command: INVALID_COMMAND"
}
```

### Operation Failures

If a command fails to execute:

```json
{
  "status": "error",
  "error": "Failed to send input: Broken pipe"
}
```

**Important:** The daemon **must not crash** on errors. It should:
1. Send an error response
2. Close the connection
3. Continue serving other requests

---

## Client Disconnection

If a client disconnects before reading the full response:
- Daemon detects broken pipe / connection reset
- Daemon discards remaining response data
- Daemon logs the event (if debugging enabled)
- Daemon continues serving other clients

The daemon **must be resilient** to clients dying mid-response.

---

## Concurrency

**Commands are processed sequentially, one at a time.** The daemon does not
process commands in parallel. This guarantees that if you send command A
then command B, A will complete before B starts.

This means:
- No race conditions between commands
- Predictable ordering
- WAIT will block all other commands until the process exits

If you need to send input while a WAIT is pending, don't use WAIT - poll
with STATUS instead.

---

## Wire Format Example

**Client sends (pressing 'i', typing 'hello', ESC, then :wq):**
```
{"type":"INPUT","data":"ihello\u001b:wq\n"}\n
```

**Daemon responds:**
```
{"status":"ok"}\n
```

**Client sends (getting screen output):**
```
{"type":"OUTPUT","format":"ascii"}\n
```

**Daemon responds (screen contains escape sequences in output):**
```
{"status":"ok","data":{"screen":"  File  Edit  View\n~\n~\n","cursor":{"row":1,"col":0},"size":{"rows":24,"cols":80}}}\n
```

**Notes:**
- Each message is a single line of JSON terminated by `\n`
- Binary data (like ESC = `\x1b`) is escaped as `\u001b` in JSON
- JSON libraries handle escaping automatically - app code uses raw strings
- Maximum message size: 10MB (reasonable limit for screen output)
- The `\n` at the end of each JSON message is the message delimiter, not part of the JSON

---

## Signal Mapping

Named signals to numbers (POSIX standard):

| Name     | Number |
|----------|--------|
| SIGHUP   | 1      |
| SIGINT   | 2      |
| SIGQUIT  | 3      |
| SIGKILL  | 9      |
| SIGTERM  | 15     |
| SIGUSR1  | 10     |
| SIGUSR2  | 12     |

Both formats are accepted. Daemon normalizes to signal number internally.
