//! Short-lived Windows self-trampoline for spawning the detached OpenCode background server.
//!
//! # Why this exists
//!
//! Windows 10 and 11 Task Manager groups background processes under an application row by walking
//! live parent-child process ancestry (`TaskManagerDataLayer.dll!BaseAggregationManager::GroupByAncestry`).
//! When `opencode-desktop.exe` spawns `opencode-cli.exe serve --service` directly, `opencode-cli.exe`
//! and every MCP server it spawns (`python.exe`, `uv.exe`, `bun.exe`, browser helpers, etc.) remain
//! live descendants of `opencode-desktop.exe` and are rolled into the `OpenCode (Rune)` app row
//! (~2+ GB attributed to the UI process).
//!
//! Passing `CREATE_NEW_PROCESS_GROUP`, `CREATE_BREAKAWAY_FROM_JOB`, or `DETACHED_PROCESS` alone
//! does not break Task Manager's parent-PID ancestry walk while the parent process is still alive.
//! Instead, `opencode-desktop.exe` spawns a short-lived copy of itself with [`FLAG`]; the helper
//! spawns the server with [`spawn_command_detached`], reports `OK <pid>` over stdout, waits for
//! the parent to open a process handle to `<pid>` (eliminating any PID-reuse or early-exit race)
//! by blocking until stdin closes, and immediately exits. Once the trampoline process exits, the
//! server's `InheritedFromUniqueProcessId` points to a dead PID, so Task Manager cleanly leaves
//! `opencode-cli.exe` and its MCP children under Background processes instead of grouping them
//! under `OpenCode (Rune)` — with no PPID spoofing or EDR-triggering APIs.
//!
//! This module is pure `std` so `apps/desktop-thin` mounts it directly and handles [`FLAG`] in
//! ~2–4 ms before ever calling `LoadLibraryW("opencode-desktop.dll")`.

#![forbid(unsafe_code)]

use std::ffi::{OsStr, OsString};
use std::io::{self, Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};

/// Internal argv[1] sentinel triggering the short-lived Windows detached-spawn trampoline.
pub(crate) const FLAG: &str = "--spawn-detached";

/// Hidden console so no window flashes while preserving `AttachConsole(pid)` +
/// `GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, pid)` graceful shutdown in `process.rs`.
/// Do NOT pass `DETACHED_PROCESS`: omitting the console breaks `CTRL_BREAK_EVENT`.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Isolates the server in its own console process group so Ctrl+C / desktop exit signals never
/// propagate to the detached background service.
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// Detaches the server from any Windows Job Object wrapping the desktop app when the job allows
/// breakaway (`JOB_OBJECT_LIMIT_BREAKAWAY_OK`).
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
/// Returned by `CreateProcess` when a wrapping Job Object disallows `CREATE_BREAKAWAY_FROM_JOB`.
const ERROR_ACCESS_DENIED: i32 = 5;
/// Byte cap for the single-line error message returned to the parent over stdout.
const MAX_ERR_MSG_BYTES: usize = 512;

/// Spawns `cmd` detached with a hidden console and its own process group, attempting
/// `CREATE_BREAKAWAY_FROM_JOB` first and falling back cleanly on `ERROR_ACCESS_DENIED` (matching
/// `features/updater/src/windows.rs`).
pub(crate) fn spawn_command_detached(cmd: &mut Command) -> io::Result<Child> {
    let base = CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
    match cmd.creation_flags(base | CREATE_BREAKAWAY_FROM_JOB).spawn() {
        Ok(child) => Ok(child),
        Err(err) if err.raw_os_error() == Some(ERROR_ACCESS_DENIED) => cmd.creation_flags(base).spawn(),
        Err(err) => Err(err),
    }
}

/// If `argv[1]` equals [`FLAG`], spawns `argv[2]` with the remaining arguments detached, performs
/// the `OK <pid>` / stdin-close handshake (or writes `ERR <code> <msg>`), and exits the process.
/// Returns immediately when not invoked in trampoline mode.
pub(crate) fn run_if_asked() {
    let mut args = std::env::args_os();
    let _exe = args.next();
    if args.next().as_deref() != Some(OsStr::new(FLAG)) {
        return;
    }
    std::process::exit(run_trampoline(args));
}

fn run_trampoline(mut args: impl Iterator<Item = OsString>) -> i32 {
    let Some(program) = args.next() else {
        write_err(0, "missing target program");
        return 1;
    };
    let mut cmd = Command::new(&program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());

    match spawn_command_detached(&mut cmd) {
        Ok(child) => {
            let pid = child.id();
            let wrote = {
                let mut out = io::stdout().lock();
                writeln!(out, "OK {pid}").and_then(|()| out.flush())
            };
            if wrote.is_ok() {
                // Keep `child` (its OS process handle) open until the parent finishes
                // `OpenProcess(pid)` and closes our stdin pipe, preventing any PID-reuse or
                // early-exit race between spawn and parent handle acquisition.
                let mut byte = [0u8; 1];
                let _ = io::stdin().read(&mut byte).ok();
            }
            drop(child);
            0
        }
        Err(err) => {
            let code = err.raw_os_error().unwrap_or(0);
            let msg = sanitize_single_line(&err.to_string(), MAX_ERR_MSG_BYTES);
            write_err(code, &msg);
            1
        }
    }
}

fn write_err(code: i32, msg: &str) {
    let mut out = io::stdout().lock();
    if writeln!(out, "ERR {code} {msg}").is_ok() {
        let _ = out.flush().ok();
    }
}

fn sanitize_single_line(text: &str, max_bytes: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max_bytes));
    for ch in text.chars() {
        let mapped = if matches!(ch, '\r' | '\n') { ' ' } else { ch };
        if out.len() + mapped.len_utf8() > max_bytes {
            break;
        }
        out.push(mapped);
    }
    out
}