//! Spawns and communicates with the standalone opencode-office-engine --stdio sidecar process.
//!
//! Uses binary-framed stdio (office-protocol) so there are no socket path limits or stale socket
//! files. On Windows, assigns the child to a Job Object with KILL_ON_JOB_CLOSE and spawns with
//! CREATE_NO_WINDOW so no console window flashes and the engine never orphans on crash.

#![allow(unsafe_code)]

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, BufWriter};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use office_protocol::{PROTOCOL_VERSION, Request, Response, read_frame, write_frame};

use super::installer::Fault;

/// Events sent from the sidecar reader thread back to the engine manager.
pub(crate) enum SidecarEvent {
    Message(Box<Response>, Vec<u8>),
    Exited { stderr: Option<String> },
}

pub(crate) struct Sidecar {
    requests: Sender<(Request, Vec<u8>)>,
    child: Arc<Mutex<Option<Child>>>,
    #[cfg(windows)]
    _job: Option<WinJob>,
}

impl Sidecar {
    pub(crate) fn spawn(bin: &Path, events: Sender<SidecarEvent>, wake: Arc<dyn Fn() + Send + Sync>) -> Result<Self, Fault> {
        let mut cmd = Command::new(bin);
        cmd.arg("--stdio").stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());

        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }

        let mut child = cmd.spawn().map_err(|e| Fault::Launch(e.to_string()))?;

        #[cfg(windows)]
        let job = WinJob::attach(&child);

        let stdin = child.stdin.take().ok_or_else(|| Fault::Launch("stdin pipe unavailable".to_owned()))?;
        let stdout = child.stdout.take().ok_or_else(|| Fault::Launch("stdout pipe unavailable".to_owned()))?;
        let stderr = child.stderr.take();

        let stderr_tail = Arc::new(Mutex::new(VecDeque::<String>::with_capacity(8)));
        if let Some(err_pipe) = stderr {
            let tail = stderr_tail.clone();
            std::thread::Builder::new()
                .name("office-engine-stderr".into())
                .spawn(move || {
                    for line in BufReader::new(err_pipe).lines().map_while(Result::ok) {
                        if let Ok(mut guard) = tail.lock() {
                            if guard.len() >= 8 {
                                guard.pop_front();
                            }
                            guard.push_back(line);
                        }
                    }
                })
                .ok();
        }

        let mut reader = BufReader::new(stdout);
        let hello = read_frame::<_, Response>(&mut reader).map_err(|e| Fault::Launch(format!("handshake read failed: {e}")))?;
        match hello {
            Some((Response::Hello { protocol, .. }, _)) if protocol == PROTOCOL_VERSION => {}
            Some((Response::Hello { protocol, .. }, _)) => {
                child.kill().ok();
                return Err(Fault::ProtocolMismatch { expected: PROTOCOL_VERSION, got: protocol });
            }
            _ => {
                child.kill().ok();
                let msg = drain_stderr(&stderr_tail);
                return Err(Fault::Stopped { stderr: msg });
            }
        }

        let (req_tx, req_rx) = mpsc::channel::<(Request, Vec<u8>)>();
        std::thread::Builder::new()
            .name("office-engine-stdin".into())
            .spawn(move || {
                let mut writer = BufWriter::new(stdin);
                while let Ok((req, payload)) = req_rx.recv() {
                    if write_frame(&mut writer, &req, &payload).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| Fault::Launch(e.to_string()))?;

        let child_slot = Arc::new(Mutex::new(Some(child)));
        let reader_child = child_slot.clone();
        std::thread::Builder::new()
            .name("office-engine-stdout".into())
            .spawn(move || {
                while let Ok(Some((resp, payload))) = read_frame::<_, Response>(&mut reader) {
                    if events.send(SidecarEvent::Message(Box::new(resp), payload)).is_err() {
                        return;
                    }
                    wake();
                }
                if let Ok(mut guard) = reader_child.lock()
                    && let Some(mut proc) = guard.take()
                {
                    proc.wait().ok();
                }
                events.send(SidecarEvent::Exited { stderr: drain_stderr(&stderr_tail) }).ok();
                wake();
            })
            .map_err(|e| Fault::Launch(e.to_string()))?;

        Ok(Self {
            requests: req_tx,
            child: child_slot,
            #[cfg(windows)]
            _job: job,
        })
    }

    pub(crate) fn send(&self, req: Request, payload: Vec<u8>) -> bool {
        self.requests.send((req, payload)).is_ok()
    }

    pub(crate) fn shutdown(&self) {
        self.requests.send((Request::Shutdown, Vec::new())).ok();
        if let Ok(mut guard) = self.child.lock()
            && let Some(mut proc) = guard.take()
        {
            proc.kill().ok();
            proc.wait().ok();
        }
    }
}

impl Drop for Sidecar {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn drain_stderr(tail: &Mutex<VecDeque<String>>) -> Option<String> {
    let guard = tail.lock().ok()?;
    let joined = guard.iter().cloned().collect::<Vec<_>>().join(" | ");
    (!joined.is_empty()).then_some(joined)
}

#[cfg(windows)]
struct WinJob(windows::Win32::Foundation::HANDLE);

// SAFETY: A Windows Job Object handle is process-wide and safe to drop from any thread.
#[cfg(windows)]
unsafe impl Send for WinJob {}
// SAFETY: Handle is never mutated after creation.
#[cfg(windows)]
unsafe impl Sync for WinJob {}

#[cfg(windows)]
impl WinJob {
    fn attach(child: &Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: Win32 Job Object creation with null security attributes and unnamed job.
        let job = unsafe { CreateJobObjectW(None, None) }.ok()?;
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        // SAFETY: info is valid for the size passed to SetInformationJobObject.
        let configured = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        }
        .is_ok();
        if !configured {
            // SAFETY: closes the job handle we just created.
            unsafe {
                windows::Win32::Foundation::CloseHandle(job).ok();
            }
            return None;
        }
        let proc_handle = HANDLE(child.as_raw_handle());
        // SAFETY: job and proc_handle are both live handles.
        if unsafe { AssignProcessToJobObject(job, proc_handle) }.is_err() {
            // SAFETY: closes the job handle we just created.
            unsafe {
                windows::Win32::Foundation::CloseHandle(job).ok();
            }
            return None;
        }
        Some(Self(job))
    }
}

#[cfg(windows)]
impl Drop for WinJob {
    fn drop(&mut self) {
        // SAFETY: self.0 was created by CreateJobObjectW and owned exclusively by this struct.
        unsafe {
            windows::Win32::Foundation::CloseHandle(self.0).ok();
        }
    }
}
