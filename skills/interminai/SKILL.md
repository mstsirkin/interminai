---
name: interminai
description: Control interactive terminal applications like vim, git rebase -i, git add -i, git add -p, apt, rclone config, sudo, w3m, and TUI apps. Can also supervise another CLI LLM (cursor-agent, codex, etc.) - approve or reject its actions by pressing y/n at confirmation prompts. Use when you need to interact with applications that require keyboard input, show prompts, menus, or have full-screen interfaces. Also use when commands fail or hang with errors like "Input is not a terminal" or "Output is not a terminal". Better than application specific hacks such as GIT_SEQUENCE_EDITOR or bypassing interactivity through file use.
allowed-tools: Shell
license: See LICENSE file
metadata:
  author: Michael S. Tsirkin <mst@kernel.org>
  version: 0.1.0
  category: terminal
---

# 🌀 an Interactive Terminal for AI (interminai)

Author: Michael S. Tsirkin <mst@kernel.org>

A terminal proxy for interactive CLI applications. See [examples.md](examples.md) and [reference.md](reference.md) for details.

## When to Use

**Use for interactive commands** that wait for input, show menus/prompts, or use full-screen interfaces (vim, git rebase -i, htop, apt, w3m).

**Use if you get errors like this "Warning: Output is not to a terminal" or "Warning: Input is not from a terminal".

**Don't use** for simple commands that just run and exit - use Shell instead.

## Quick Start

```bash
# 1. Start session (prints socket path to use in subsequent commands)
./scripts/interminai start -- vim /tmp/test.txt
# Output:
#   PID: 12345
#   Socket: /tmp/interminai-aBc123/socket
#   Auto-generated: true

# 2. Use the socket path shown above for all subsequent commands
./scripts/interminai input --socket /tmp/interminai-aBc123/socket --text ':wq\r'

# 3. Check screen
./scripts/interminai output --socket /tmp/interminai-aBc123/socket

# 4. Clean up (always!)
./scripts/interminai stop --socket /tmp/interminai-aBc123/socket
```

Just read the socket path from the `start` output and use it directly - no need to parse into variables.

## Gemini CLI command approval

In Gemini CLI 0.65.0, the skill is discoverable, but Gemini's shell safety check
marks the socket path printed by `start` as untrusted tool output. Reusing that
path in `output`, `input`, or `stop` requires confirmation. In interactive Gemini,
review the command and use **Allow once**; subsequent commands may prompt again.
In headless mode (`gemini -p`), the same check returns **Tool execution denied by
policy**, even with `--approval-mode yolo`, before interminai runs.

This is a Gemini approval limitation, not a lost terminal session or a PTY input
failure. Reading command usage/help can also mark `--socket` itself as untrusted,
so even `echo --socket` may then need confirmation. Do not encode or rewrite a
denied command to evade the check. Use interactive approval, or the configured
interminai MCP tools for an authorized unattended workflow.

## Essential Commands

- `start [--scrollback N] -- COMMAND` - Start application (prints socket path on stdout, scrollback buffer default 10000)
- `input --socket PATH --text 'text'` - Send input (escapes: `\r` `\n` `\e` `\t` `\xHH` see also: "Pressing Enter")
- `output --socket PATH` - Get screen + scrollback (add `--cursor print` for cursor, `--from N --to M` for ranges)
- `status --socket PATH` - Check running state, activity, size, and scrollback usage
- `status --socket PATH --quiet` - Check if running (exit 0) or exited (exit 1, prints exit code)
- `wait --socket PATH` - Wait for activity (any output), prints activity and exit status
- `wait --socket PATH --quiet` - Wait for process to exit (prints exit code)
- `wait --socket PATH --line N` - Wait until line N changes (1-based)
- `wait --socket PATH --line N --not-contains PATTERN` - Wait until line N does NOT contain PATTERN
- `wait --socket PATH --line N --contains PATTERN` - Wait until line N contains PATTERN
- `stop --socket PATH` - Stop session (also cleans up auto-generated socket)

## Key Best Practices

1. **Auto-generated sockets**: Don't specify `--socket` on start, read the path from output
2. **Always clean up**: `stop` when done (auto-cleans socket)
3. **Check output after each input** - don't blindly chain commands
4. **Add delays**: `sleep 0.2` after input for processing
5. **Set GIT_EDITOR=vim** for git rebase -i, git commit, etc.
6. **If screen garbled**: Use the application's redraw command. Vim supports `\f` (Ctrl+L); Git patch prompts do not. See "Git patch selection" below.
7. **NEVER poll with grep/sleep loops**: Use `wait` to block until something changes. Use `wait --line N --not-contains PATTERN` to wait for a busy indicator to disappear. See "Waiting for CLI LLM Idle State" below.
8. **Output is limited**: No need to pipe to head/tail - output always ever gives you one screen. 25 lines by default.
9. **Use scrollback if output scrolled off**: Start with `output --from -100 --to 0` to check the last 100 scrollback lines. Need more? `output --from -200 --to -100`, and so on. Keep iterating back in chunks until you find what you need.
10. **Increase scrollback for heavy output**: If a command will produce a lot of output (e.g., `make`, `cargo build`, `git log`), start the session with `--scrollback 50000` or more.

## Checking Activity (Recommended for LLMs)

Use `status` to check if there's new terminal output without blocking. This is
useful if you are running e.g. LLMs like Claude or Codex and want to decide
whether to fetch new output or wait longer.

```bash
./scripts/interminai status --socket /tmp/interminai-xxx/socket
# Output:
#   Running: true
#   Activity: true
```

**Pattern for efficient polling:**

```bash
# After sending input, check if there's activity before fetching output
./scripts/interminai input --socket $SOCK --text 'make build\r'
sleep 0.5

# Check activity without blocking
./scripts/interminai status --socket $SOCK
# If Activity: true, fetch output
# If Activity: false, wait longer or send more input
```

This avoids repeatedly calling `output` when nothing has changed, saving context window
space and reducing noise. The activity flag is set when PTY output is received and
cleared by `status` or `wait`.

## Waiting for CLI LLM Idle State (cursor-agent, codex, etc.)

When supervising CLI LLMs like cursor-agent, you need to detect when they finish
processing and are waiting for input.

**Busy/Idle Indicators by CLI LLM:**

| CLI | Busy Pattern | Idle Pattern |
|-----|-------------|--------------|
| **cursor-agent** | `ctrl+c to stop` on input line | `→ Add a follow-up` |
| **codex** | `Working (Ns • esc to interrupt)` | `›` prompt |
| **gemini** | `Thinking... (esc to cancel, Ns)` | `>` in input box |
| **claude** | `✶ <word>… (ctrl+c to interrupt · Ns)` | `❯` prompt |

**Approval prompts:**
- **cursor-agent**: "Run this command?" dialog
- **codex**: Shows command and waits for y/n
- **gemini**: "Allow execution of: ..." modal with options
- **claude**: Permission prompts (unless using --dangerously-skip-permissions)

**Detection Strategy** (line-based wait):

1. Find the line number containing the input prompt (e.g., line with `ctrl+c to stop`)
2. Wait until that line no longer contains `ctrl+c to stop`

**Example: Supervising cursor-agent**

```bash
# Start cursor-agent
./scripts/interminai start --size 120x40 -- cursor-agent
# Output: Socket: /tmp/interminai-xxx/socket

SOCK=/tmp/interminai-xxx/socket

# Send a prompt
./scripts/interminai input --socket $SOCK --text 'Write hello world in Python'
sleep 0.1
./scripts/interminai input --socket $SOCK --text '\r'

# Show full screen with line numbers to find 'ctrl+c to stop'.
# IMPORTANT: always read the full colored output yourself - never pipe
# to grep/head or use --no-color when looking for line numbers.
# You must see the whole screen to tell a UI prompt from random text.
./scripts/interminai output --socket $SOCK -n

# Find the line number that has 'ctrl+c to stop' (the input prompt
# line during generation) and wait for it to change
timeout 120 ./scripts/interminai wait --socket $SOCK \
  --line $INPUT_LINE --not-contains 'ctrl+c to stop'

# Now cursor-agent is idle (or showing approval prompt), check full screen.
# Look for 'Run this command?' or idle prompt yourself - do not grep.
./scripts/interminai output --socket $SOCK
# if you see 'Run this command?'
# Approval prompt - approve with 'y' or skip with 'n'
./scripts/interminai input --socket $SOCK --text 'y'
# otherwise - Idle - ready for next command
  echo "cursor-agent is idle"
```

**Why line-based?** The input line number stays relatively stable during generation.
Waiting for that specific line and changing output manually avoids false
positives from pattern matches elsewhere on screen.

**DO NOT** use grep/sleep polling loops to wait for a CLI LLM to finish:

```bash
# BAD - wastes time and context window
for attempt in $(seq 1 60); do
    sleep 10
    interminai output --socket $SOCK --no-color | grep 'ctrl+c to stop' || break
done
```

Use `wait --line N --not-contains PATTERN` instead -- it blocks efficiently
until the condition is met, with no polling overhead.

## Terminal Size

Default terminal size is 80x24. If not enough context fits on screen, use `--size` on start or `resize` to increase the window. Don't go overboard to avoid filling your context with excessive output.

```bash
# Start with larger terminal
./scripts/interminai start --size 80x256 -- COMMAND

# Or resize during session (use socket path from start output)
./scripts/interminai resize --socket /tmp/interminai-xxx/socket --size 80x256
```

## Vim Navigation Tips

Exact counts for `h`/`j`/`k`/`l` are critical - cursor position after `dd` isn't always intuitive. Prefer:

- `:<number>` - Go to line directly (`:5\rdd`)
- `/<pattern>` - Search for text (`/goodbye\rdd`)
- `gg`/`G` - Anchor from known position
- `--cursor print` - Check position after operations
- `:%s/old/new/gc` - Search and replace with confirmation (`y`/`n` for each match)

## Complex Edits Shortcut

For complex multi-line edits, another option is to edit outside vim:

1. Use `output` to observe the file name
2. Use the Edit tool to modify the file directly
3. In vim, reload the file (`:e!\r`) or simply exit (`:q!\r`)

This avoids tricky vim navigation for large or intricate changes.

However, if editing is going to use sed anyway, using :%s/old/new/gc within vim
is more robust and more powerful as it shows you each change.

## Pressing Enter: `\n` vs `\r`

Traditional Unix apps accept either `\n` (LF) or `\r` (CR) for Enter because the
kernel TTY driver translates CR to LF when the ICRNL flag is set (default in
"cooked" mode). However, some modern apps (especially React/Ink-based TUIs like
cursor-agent) run in raw mode with ICRNL disabled, and only recognize `\r`.

**Best practice**: Always use `\r` for Enter/submit. It works universally:
- Traditional apps: kernel translates `\r` → `\n` (if ICRNL set)
- Raw-mode apps: receive `\r` directly as expected

Use `\n` only when you specifically want to add a newline to multiline input
(like continuing to type on a new line without submitting).

```bash
# Submit a command (use \r)
./scripts/interminai input --socket /tmp/interminai-xxx/socket --text 'hello world\r'

# Multiline input (use \n for newlines, \r to submit)
./scripts/interminai input --socket /tmp/interminai-xxx/socket --text 'line1\nline2\nline3\r'
```

## Git patch selection (`git add -p`)

**Match the input to Git's mode.** By default, hunk decisions require Enter:
send `--text 'y\r'`, `--text 'n\r'`, etc. A bare `y` is echoed but remains
buffered until Enter; that is not a PTY delivery failure. With
`interactive.singleKey=true`, send just `--text 'y'` (no Enter). To make the
mode predictable without changing repository configuration, start with:

```bash
GIT_EDITOR=vim ./scripts/interminai start -- \
  git -c interactive.singleKey=false add -p -- path/to/file
# Read the displayed socket path, then inspect the first hunk:
./scripts/interminai output --socket /tmp/interminai-xxx/socket
./scripts/interminai input --socket /tmp/interminai-xxx/socket --text 'y\r'
./scripts/interminai output --socket /tmp/interminai-xxx/socket
```

**Verify progress using the current prompt.** An accepted `y` advances to the
next undecided hunk, but Git applies the selected hunks after finishing the
file's selection. An external `git diff --cached` can still be empty while
Git is asking about later hunks in that file. Finish the decisions, or send
`q\r` to keep accepted hunks and skip the rest; then wait for Git to exit and
inspect `git diff --cached` and `git diff`. In single-key mode use `q`.
`stop` is cleanup, not a substitute for finishing Git's selection.

**Inspect before sending another decision.** `s` splits a hunk when offered;
`e` opens it in `GIT_EDITOR`. After the editor exits, inspect Git's next prompt:
an invalid edit can ask whether to edit again. To abandon a Vim hunk edit,
delete its contents and save (`:%d\r:wq\r`); `:q!` leaves the original patch
intact and can therefore stage it. `git add -i` menus and file selection still
require Enter, even when its patch prompts use single-key mode.

**Recover the display using Git's commands.** Ctrl+L is not a Git redraw key.
Use `p\r` to print the current hunk when `p` is offered (`p` in single-key
mode), or `?\r` for help. For older Git versions, navigate away and back using
the offered `j`/`k` commands, or inspect scrollback with
`output --from -100 --to 0`. Git need not redraw on terminal resize. Older
Python interminai versions cleared the display on resize; this is a screen
buffer bug, not evidence that input was lost. Prefer setting `--size` at
startup on those versions.

**New files need intent-to-add.** `git add -p` skips untracked files. Run
`git add -N -- path/to/new-file` first, then use patch selection (`e` can select
individual added lines). Verify the resulting staged and unstaged diffs.
See the [complete patch example](examples.md#git-patch-selection-git-add--p).

## Modern TUI Apps (Ink/React-based)

Apps built with React/Ink (like cursor-agent) need a delay between typing text
and pressing Enter. Sending text and Enter in a single input call doesn't work
because React's internal state isn't ready for the Enter keystroke.

**Key finding**: Output polling alone is NOT sufficient. Even after text appears
on screen, React's state machine may not be ready. A time delay is required.

**Simple pattern (recommended)**:

```bash
# Send text, wait, then send Enter
./scripts/interminai input --socket /tmp/interminai-xxx/socket --text 'your prompt here'
sleep 0.1
./scripts/interminai input --socket /tmp/interminai-xxx/socket --text '\r'
```

**Why this works**: The 100ms delay gives React's event loop time to process the
input and update its internal state before receiving the Enter keystroke.

Use `debug` command to check if app is in raw mode (no ICRNL flag).

## Long lived shell sessions

It is possible to create a shell interminai session and pass commands to it.

**Tip**: Sudo caches credentials per-TTY. Each `interminai start` creates a new PTY,
so sudo prompts every time even if you recently authenticated elsewhere. Use a
long-lived shell session to run multiple sudo commands with a single password prompt.

```bash
GIT_EDITOR=vim ./scripts/interminai start -- bash
# Output shows: Socket: /tmp/interminai-xxx/socket

sleep 0.5
./scripts/interminai output --socket /tmp/interminai-xxx/socket
# ... send commands now, using the socket path from above ...
./scripts/interminai input --socket /tmp/interminai-xxx/socket --text 'vim foo.txt\r'
./scripts/interminai input --socket /tmp/interminai-xxx/socket --text ':wq\r'
./scripts/interminai input --socket /tmp/interminai-xxx/socket --text 'vim bar.txt\r'
./scripts/interminai input --socket /tmp/interminai-xxx/socket --text ':wq\r'
./scripts/interminai input --socket /tmp/interminai-xxx/socket --text 'exit\r'
./scripts/interminai wait --socket /tmp/interminai-xxx/socket
```

## Git Example

```bash
GIT_EDITOR=vim ./scripts/interminai start -- git rebase -i HEAD~3
# Output shows: Socket: /tmp/interminai-xxx/socket

sleep 0.5
./scripts/interminai output --socket /tmp/interminai-xxx/socket
# ... edit with input commands, using the socket path from above ...
./scripts/interminai input --socket /tmp/interminai-xxx/socket --text ':wq\r'
./scripts/interminai wait --socket /tmp/interminai-xxx/socket
```

**Never use `--no-color`** unless piping to grep/head/tail. This includes
when an LLM is reading the output -- colors are shown to the user and help
distinguish UI elements, prompts, and content on screen.

```bash
# Normal viewing - no --no-color flag:
./scripts/interminai output --socket /tmp/interminai-xxx/socket

# ONLY IF piping to grep/head/tail - add --no-color:
./scripts/interminai output --socket /tmp/interminai-xxx/socket --no-color | grep pattern
./scripts/interminai output --socket /tmp/interminai-xxx/socket --no-color | tail -5
```

See [reference.md](reference.md) for full command documentation.

## Password Input

When a command prompts for a password (sudo, ssh, etc.), **do not** try to handle the
password yourself. Instead, tell the user to run `interminai input --password` themselves:

```bash
./scripts/interminai start -- sudo apt update
# Output shows: Socket: /tmp/interminai-xxx/socket

sleep 0.5
./scripts/interminai output --socket /tmp/interminai-xxx/socket
# Shows: [sudo] password for user:

# IMPORTANT: Tell the user to run interminai input --password
echo "Password required. Please run: interminai input --socket /tmp/interminai-xxx/socket --password"
# User runs the command, types password, and it's sent to sudo

./scripts/interminai wait --socket /tmp/interminai-xxx/socket
```

The `--password` flag:
- Prompts user to type password and press Enter to submit (sent as `\r`)
- Reads input with echo disabled (password not visible)

## Human Terminal Attach

For password entry, watching the program, or any interaction that should
be done by a human, tell the user to run `interminai terminal` in their own
terminal instead - they get the live screen and type directly:

```bash
./scripts/interminai start -- sudo apt update
# Output shows: Socket: /tmp/interminai-xxx/socket

sleep 0.5
echo "Password required. Please run: interminai terminal --socket /tmp/interminai-xxx/socket"
# The user sees the real sudo prompt and types the password

./scripts/interminai wait --socket /tmp/interminai-xxx/socket
```

The session resizes to the user's terminal on attach and back on detach.
Use `--ro` for watch-only, `--ignore-term` if the daemon rejects the
user's TERM. Only one terminal can be attached at a time; the session
keeps running after the user disconnects. See the reference for details.
`input --password` still works and is preferable for scripted use.
