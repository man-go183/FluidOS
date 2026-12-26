//! Embed `assets/fluidos.ico` into the engine-host binary via `rc.exe`.
//!
//! Deliberately best-effort: if the icon or `rc.exe` cannot be found (or the
//! resource compiler fails), the build still succeeds — the exe simply
//! ships without a custom icon. This script must never fail the build.

use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Slint compilation must be fatal and visible (slint-build docs:
    // unwrap the result). Swallowing it leaves SLINT_INCLUDE_GENERATED
    // undefined and masks the real .slint errors.
    slint_build::compile("ui/launcher.slint").expect("Slint compilation failed");
    println!("cargo:rerun-if-changed=ui/launcher.slint");
    if let Err(message) = embed_resources() {
        eprintln!("warning: FluidOS icon not embedded ({message})");
    }
}

fn embed_resources() -> Result<(), String> {
    let manifest_dir = PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").map_err(|_| "CARGO_MANIFEST_DIR unset".to_string())?,
    );
    let icon = manifest_dir.join("../../assets/fluidos.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    if !icon.exists() {
        return Err(format!("icon not found at {}", icon.display()));
    }
    // Compatibility manifest (supportedOS GUIDs only): stops the
    // version lie — GetVersionEx/RtlGetVersion otherwise report 6.2
    // on Windows 10/11, which leaks into the JS-visible osVersion.
    // No dpiAwareness/trustInfo elements, so DPI/UAC behavior is
    // unchanged from shipping without a manifest.
    let manifest = manifest_dir.join("fluidos.manifest");
    println!("cargo:rerun-if-changed={}", manifest.display());
    if !manifest.exists() {
        return Err(format!("manifest not found at {}", manifest.display()));
    }
    let rc_exe = find_rc_exe().ok_or_else(|| "rc.exe not found".to_string())?;
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").map_err(|_| "OUT_DIR unset".to_string())?);
    let rc_path = out_dir.join("fluidos.rc");
    let res_path = out_dir.join("fluidos.res");
    // Resource statements: id 1 ICON becomes the application icon;
    // id 1 RT_MANIFEST is CREATEPROCESS_MANIFEST_RESOURCE_ID.
    let rc_text = format!(
        "1 ICON \"{}\"\r\n1 RT_MANIFEST \"{}\"\r\n",
        icon.display(),
        manifest.display()
    );
    std::fs::write(&rc_path, rc_text).map_err(|e| format!("cannot write .rc file: {e}"))?;
    let status = std::process::Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .map_err(|e| format!("cannot run rc.exe: {e}"))?;
    if !status.success() {
        return Err(format!("rc.exe exited with {status}"));
    }
    if !res_path.exists() {
        return Err("rc.exe produced no .res file".to_string());
    }
    println!("cargo:rustc-link-arg={}", res_path.display());
    // Visible in the Actions build log: proves (or refutes) that the
    // icon+manifest resources actually embedded on CI.
    println!(
        "cargo:warning=FluidOS resources embedded (icon+manifest) from {}",
        res_path.display()
    );
    Ok(())
}

fn find_rc_exe() -> Option<PathBuf> {
    // PATH lookup first.
    if let Ok(paths) = std::env::var("PATH") {
        for dir in paths.split(';') {
            let candidate = Path::new(dir).join("rc.exe");
            if candidate.exists() {
                return Some(candidate);
            }
        }
    }
    // Windows SDK installs: ...\Windows Kits\10\bin\<version>\x64\rc.exe
    for base in [
        r"C:\Program Files (x86)\Windows Kits\10\bin",
        r"C:\Program Files\Windows Kits\10\bin",
    ] {
        let Ok(entries) = std::fs::read_dir(base) else {
            continue;
        };
        for entry in entries.flatten() {
            for sub in ["x64/rc.exe", "rc.exe"] {
                let candidate = entry.path().join(sub);
                if candidate.exists() {
                    return Some(candidate);
                }
            }
        }
    }
    None
}
