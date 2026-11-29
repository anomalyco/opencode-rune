//! Downloads, verifies, unpacks, and atomically installs one office-engine release into
//! <state>/office-engine/<version>/.
//!
//! Windows and Linux archives are .tar.zst (ustar wrapped in zstd); macOS archives are .zip
//! unpacked with /usr/bin/ditto -x -k.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::installer::{
    ENGINE_BUNDLE_NAME, Fault, Installed, NO_DIRS, TRUST_MARKER, bin_in, err_write, is_complete,
    is_reparse_or_symlink, remove_old, try_engines_root,
};
use super::source::{Release, marker};

static STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Installs release into the user state dir, calling on_progress during download and
/// on_verifying once bytes are verified and unpacking/signature checks begin.
pub(crate) fn install(
    release: &Release,
    on_progress: impl FnMut(u64, Option<u64>),
    mut on_verifying: impl FnMut(),
) -> Result<Installed, Fault> {
    let root = try_engines_root().ok_or(Fault::Dirs(NO_DIRS))?;
    std::fs::create_dir_all(&root).map_err(|e| err_write(&e))?;

    let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    let staging = root.join(format!(".{}.staging-{}-{seq}", release.version, std::process::id()));
    std::fs::create_dir_all(&staging).map_err(|e| err_write(&e))?;

    let result = install_in(&root, &staging, release, on_progress, &mut on_verifying);
    if result.is_err() {
        std::fs::remove_dir_all(&staging).ok();
    }
    result
}

fn install_in(
    root: &Path,
    staging: &Path,
    release: &Release,
    on_progress: impl FnMut(u64, Option<u64>),
    on_verifying: &mut dyn FnMut(),
) -> Result<Installed, Fault> {
    let archive = staging.join("archive.bin");
    super::download::fetch_archive(release, &archive, on_progress)?;
    on_verifying();

    let unpacked = staging.join("unpacked");
    std::fs::create_dir_all(&unpacked).map_err(|e| err_write(&e))?;
    if cfg!(target_os = "macos") && release.url.to_ascii_lowercase().ends_with(".zip") {
        unpack_zip_macos(&archive, &unpacked)?;
    } else {
        unpack_tar_zst(&archive, &unpacked)?;
    }
    std::fs::remove_file(&archive).ok();

    let bundle = unpacked.join(ENGINE_BUNDLE_NAME);
    if !is_complete(&unpacked) {
        return Err(Fault::Corrupt);
    }
    super::trust::verify_bundle(&release.trust, &bundle)?;

    std::fs::write(unpacked.join(TRUST_MARKER), marker(&release.trust, &release.sha256)).map_err(|e| err_write(&e))?;

    let target = root.join(release.version.to_string());
    if target.exists() {
        if is_complete(&target) && super::source::accepts_install(&target) {
            std::fs::remove_dir_all(staging).ok();
            remove_old(root, release.version);
            return Ok(Installed { version: Some(release.version), bin: bin_in(&target) });
        }
        std::fs::remove_dir_all(&target).ok();
    }
    std::fs::rename(&unpacked, &target).map_err(|e| err_write(&e))?;
    std::fs::remove_dir_all(staging).ok();
    remove_old(root, release.version);

    Ok(Installed { version: Some(release.version), bin: bin_in(&target) })
}

#[cfg(target_os = "macos")]
fn unpack_zip_macos(archive: &Path, dest: &Path) -> Result<(), Fault> {
    let ok = std::process::Command::new("/usr/bin/ditto")
        .args(["-x", "-k"])
        .arg(archive)
        .arg(dest)
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return Err(Fault::Corrupt);
    }
    let mut stack = vec![dest.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { return Err(Fault::Corrupt) };
        for entry in entries.flatten() {
            let p = entry.path();
            if is_reparse_or_symlink(&p) {
                return Err(Fault::Corrupt);
            }
            if p.is_dir() {
                stack.push(p);
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn unpack_zip_macos(_archive: &Path, _dest: &Path) -> Result<(), Fault> {
    Err(Fault::Corrupt)
}

/// Safely unpacks a ustar archive compressed with zstd into dest, rejecting path traversal,
/// links, absolute paths, and any entry outside ENGINE_BUNDLE_NAME.
fn unpack_tar_zst(archive: &Path, dest: &Path) -> Result<(), Fault> {
    let file = File::open(archive).map_err(|e| err_write(&e))?;
    let mut dec = zstd::stream::read::Decoder::new(file).map_err(|_| Fault::Corrupt)?;
    let mut header = [0u8; 512];
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        if !read_header(&mut dec, &mut header)? {
            break;
        }
        if header.iter().all(|&b| b == 0) {
            break;
        }
        let typeflag = header[156];
        let size = parse_octal(&header[124..136]).ok_or(Fault::Corrupt)?;
        let mode = parse_octal(&header[100..108]).unwrap_or(0o644) as u32;
        let rel = tar_path(&header).ok_or(Fault::Corrupt)?;
        let target = safe_join(dest, &rel).ok_or(Fault::Corrupt)?;

        match typeflag {
            b'5' => {
                std::fs::create_dir_all(&target).map_err(|e| err_write(&e))?;
            }
            0 | b'0' => {
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| err_write(&e))?;
                }
                if is_reparse_or_symlink(&target) {
                    return Err(Fault::Corrupt);
                }
                let mut out = File::create(&target).map_err(|e| err_write(&e))?;
                let mut rem = size;
                while rem > 0 {
                    let want = rem.min(buf.len() as u64) as usize;
                    dec.read_exact(&mut buf[..want]).map_err(|_| Fault::Corrupt)?;
                    out.write_all(&buf[..want]).map_err(|e| err_write(&e))?;
                    rem -= want as u64;
                }
                out.flush().map_err(|e| err_write(&e))?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let perms = if mode & 0o111 != 0 { 0o755 } else { 0o644 };
                    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(perms)).map_err(|e| err_write(&e))?;
                }
                #[cfg(not(unix))]
                let _ = mode;
            }
            _ => return Err(Fault::Corrupt),
        }

        let pad = (512 - (size % 512)) % 512;
        if pad > 0 {
            dec.read_exact(&mut buf[..pad as usize]).map_err(|_| Fault::Corrupt)?;
        }
    }
    Ok(())
}

fn read_header(reader: &mut impl Read, buf: &mut [u8; 512]) -> Result<bool, Fault> {
    let mut filled = 0;
    while filled < 512 {
        match reader.read(&mut buf[filled..]) {
            Ok(0) if filled == 0 => return Ok(false),
            Ok(0) => return Err(Fault::Corrupt),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(Fault::Corrupt),
        }
    }
    Ok(true)
}

fn parse_octal(field: &[u8]) -> Option<u64> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let s = std::str::from_utf8(&field[..end]).ok()?.trim();
    if s.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(s, 8).ok()
}

fn tar_path(header: &[u8; 512]) -> Option<String> {
    fn cstr(slice: &[u8]) -> Option<&str> {
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        std::str::from_utf8(&slice[..end]).ok()
    }
    let name = cstr(&header[0..100])?;
    let prefix = cstr(&header[345..500])?;
    if prefix.is_empty() {
        Some(name.to_owned())
    } else {
        Some(format!("{prefix}/{name}"))
    }
}

fn safe_join(dest: &Path, raw: &str) -> Option<PathBuf> {
    let trimmed = raw.trim_end_matches('/');
    if trimmed.is_empty() || trimmed.contains('\\') || trimmed.contains(':') {
        return None;
    }
    let mut out = dest.to_path_buf();
    let mut first = None;
    for comp in Path::new(trimmed).components() {
        match comp {
            Component::Normal(part) => {
                if first.is_none() {
                    first = part.to_str();
                }
                out.push(part);
            }
            _ => return None,
        }
    }
    (first == Some(ENGINE_BUNDLE_NAME)).then_some(out)
}
