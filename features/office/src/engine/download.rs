//! HTTP and file: archive download with streaming SHA-256 verification and progress updates.

use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

use sha2::{Digest, Sha256};

use super::installer::{Fault, Net, err_write};
use super::source::{Release, file_path};

pub(crate) fn agent(timeout: Duration) -> ureq::Agent {
    net_trust::agent_config().timeout_global(Some(timeout)).build().into()
}

/// Downloads release into dest, calling on_progress(downloaded, total), and verifies exact
/// byte size and SHA-256 before returning.
pub(crate) fn fetch_archive(
    release: &Release,
    dest: &Path,
    mut on_progress: impl FnMut(u64, Option<u64>),
) -> Result<(), Fault> {
    if let Some(path) = file_path(&release.url) {
        return copy_verified(&path, dest, release, &mut on_progress);
    }
    let agent = agent(Duration::from_secs(300));
    let mut resp = agent.get(&release.url).call().map_err(|e| request_fault(&release.url, e))?;
    let mut reader = resp.body_mut().as_reader();
    stream_to_file(&mut reader, dest, release, &mut on_progress)
}

fn copy_verified(
    src: &Path,
    dest: &Path,
    release: &Release,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), Fault> {
    let mut file = File::open(src).map_err(|_| Fault::NotPublished)?;
    stream_to_file(&mut file, dest, release, on_progress)
}

fn stream_to_file(
    reader: &mut dyn Read,
    dest: &Path,
    release: &Release,
    on_progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<(), Fault> {
    let mut out = File::create(dest).map_err(|e| err_write(&e))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    let mut written: u64 = 0;
    let mut last_report: u64 = 0;
    let total = Some(release.size);
    on_progress(0, total);
    loop {
        let n = reader.read(&mut buf).map_err(|e| {
            if written > 0 {
                Fault::Interrupted { have: written, total: release.size }
            } else {
                io_fault(&release.url, &e)
            }
        })?;
        if n == 0 {
            break;
        }
        let chunk = &buf[..n];
        hasher.update(chunk);
        out.write_all(chunk).map_err(|e| err_write(&e))?;
        written += n as u64;
        if written > release.size {
            return Err(Fault::Corrupt);
        }
        if written.saturating_sub(last_report) >= 128 * 1024 || written == release.size {
            last_report = written;
            on_progress(written, total);
        }
    }
    out.flush().map_err(|e| err_write(&e))?;
    if written != release.size {
        return Err(Fault::Interrupted { have: written, total: release.size });
    }
    let digest: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if digest != release.sha256 {
        return Err(Fault::Corrupt);
    }
    Ok(())
}

pub(crate) fn request_fault(url: &str, err: ureq::Error) -> Fault {
    let host = Fault::host(url);
    match err {
        ureq::Error::StatusCode(code) => match code {
            401 | 403 | 407 | 451 => Fault::Blocked { host, status: code },
            _ => Fault::Server { host, status: code },
        },
        ureq::Error::HostNotFound => Fault::Unreachable { host, why: Net::NotFound },
        ureq::Error::ConnectionFailed => Fault::Unreachable { host, why: Net::Refused },
        ureq::Error::Timeout(_) => Fault::Unreachable { host, why: Net::TimedOut },
        ureq::Error::Tls(_) | ureq::Error::BadUri(_) => Fault::Unreachable { host, why: Net::Secure },
        ureq::Error::ConnectProxyFailed(_) => Fault::Unreachable { host, why: Net::Proxy },
        ureq::Error::Io(e) => io_fault(url, &e),
        _ => Fault::Unreachable { host, why: Net::Other },
    }
}

pub(crate) fn io_fault(url: &str, err: &std::io::Error) -> Fault {
    let host = Fault::host(url);
    let why = match err.kind() {
        std::io::ErrorKind::TimedOut => Net::TimedOut,
        std::io::ErrorKind::ConnectionRefused => Net::Refused,
        _ => Net::Other,
    };
    Fault::Unreachable { host, why }
}
