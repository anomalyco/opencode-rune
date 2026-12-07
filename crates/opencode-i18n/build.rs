use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn main() -> std::io::Result<()> {
    let out = PathBuf::from(std::env::var_os("OUT_DIR").unwrap_or_default());
    println!("cargo:rustc-check-cfg=cfg(bundle_assets)");
    println!("cargo:rerun-if-env-changed=OPENCODE_RUNE_BUNDLE_ASSETS");
    let bundled = std::env::var_os("OPENCODE_RUNE_BUNDLE_ASSETS").is_some_and(|v| v == "1")
        && std::env::var_os("CARGO_CFG_TARGET_OS").is_some_and(|os| os == "macos" || os == "windows");
    if !bundled {
        return rune_i18n::codegen::generate(Path::new("locales"), &out);
    }
    // Packaged macOS (`apps/desktop/scripts/build-app.sh`) and Windows
    // (`apps/installer/scripts/package.ps1`) builds keep English embedded in the binary and ship
    // every other language as `<id>.txt` and `<id>.spans` (`src/bundle.rs`): on macOS XProtect
    // reads every byte of a new exe before launch, and on Windows it trims ~8 MiB of unused
    // `.rdata` from `opencode-desktop.dll`. The files go beside the binary
    // (`target/[<triple>/]<profile>/i18n`), where the packaging scripts pick them up.
    println!("cargo:rustc-cfg=bundle_assets");
    rune_i18n::codegen::generate_later(Path::new("locales"), &out)?;
    let Some(profile) = out.ancestors().nth(3) else { return Ok(()) };
    let beside = profile.join("i18n");
    std::fs::create_dir_all(&beside)?;
    let mut written = HashSet::new();
    for entry in std::fs::read_dir(out.join("i18n"))? {
        let entry = entry?;
        let name = entry.file_name();
        // Locale 0 (`en`) is always embedded in the binary by `generate_later`.
        if name == "en.txt" || name == "en.spans" {
            continue;
        }
        std::fs::copy(entry.path(), beside.join(&name))?;
        written.insert(name);
    }
    // Remove stale locale files if a locale was dropped or renamed across incremental builds.
    for entry in std::fs::read_dir(&beside)? {
        let entry = entry?;
        if !written.contains(&entry.file_name()) {
            std::fs::remove_file(entry.path()).ok();
        }
    }
    Ok(())
}
