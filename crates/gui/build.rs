use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let Ok(manifest_dir) = env::var("CARGO_MANIFEST_DIR") else {
        return;
    };
    let Ok(out_dir) = env::var("OUT_DIR") else {
        return;
    };

    let ico_path = PathBuf::from(&manifest_dir).join("../../assets/icon.ico");
    let Ok(canonical_ico) = fs::canonicalize(&ico_path) else {
        println!(
            "cargo:warning=assets/icon.ico not found at {}; skipping Windows icon resource",
            ico_path.display()
        );
        return;
    };

    // Strip Win32 verbatim prefix (\\?\) and normalize slashes for rc.exe / llvm-rc.
    let ico_rc_str = canonical_ico
        .to_string_lossy()
        .trim_start_matches(r"\\?\")
        .replace('\\', "/");

    let rc_path = Path::new(&out_dir).join("anistream.rc");
    let res_path = Path::new(&out_dir).join("anistream.res");
    if let Err(err) = fs::write(&rc_path, format!("1 ICON \"{ico_rc_str}\"\n")) {
        println!("cargo:warning=failed to write {}: {err}", rc_path.display());
        return;
    }

    if let Some((compiler, kind)) = find_windows_resource_compiler() {
        let mut cmd = Command::new(&compiler);
        match kind {
            RcKind::MsvcRc => {
                cmd.arg("/nologo").arg("/fo").arg(&res_path).arg(&rc_path);
            }
            RcKind::LlvmRc => {
                cmd.arg("/FO").arg(&res_path).arg(&rc_path);
            }
            RcKind::Windres => {
                cmd.arg("-i")
                    .arg(&rc_path)
                    .arg("-O")
                    .arg("coff")
                    .arg("-o")
                    .arg(&res_path);
            }
        }
        match cmd.status() {
            Ok(status) if status.success() && res_path.is_file() => {
                println!("cargo:rustc-link-arg-bin=anistream-gui={}", res_path.display());
            }
            Ok(status) => {
                println!(
                    "cargo:warning=resource compiler {} exited with status {status}",
                    compiler.display()
                );
            }
            Err(err) => {
                println!(
                    "cargo:warning=failed to run resource compiler {}: {err}",
                    compiler.display()
                );
            }
        }
    } else {
        println!("cargo:warning=Windows resource compiler (rc.exe/llvm-rc/windres) not found");
    }
}

#[derive(Clone, Copy)]
enum RcKind {
    MsvcRc,
    LlvmRc,
    Windres,
}

fn find_windows_resource_compiler() -> Option<(PathBuf, RcKind)> {
    let arch_dir = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };

    if env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("gnu")
        && let Some(p) = find_in_path("x86_64-w64-mingw32-windres")
            .or_else(|| find_in_path("windres"))
            .or_else(|| find_in_path("windres.exe"))
    {
        return Some((p, RcKind::Windres));
    }

    if let Some(p) = find_in_path("rc.exe").or_else(|| find_in_path("rc")) {
        return Some((p, RcKind::MsvcRc));
    }
    if let Some(p) = find_in_path("llvm-rc.exe").or_else(|| find_in_path("llvm-rc")) {
        return Some((p, RcKind::LlvmRc));
    }

    for env_key in ["ProgramFiles(x86)", "ProgramFiles"] {
        if let Ok(pf) = env::var(env_key) {
            let kits_bin = PathBuf::from(pf).join("Windows Kits").join("10").join("bin");
            if let Ok(entries) = fs::read_dir(&kits_bin) {
                let mut versions: Vec<PathBuf> = entries
                    .filter_map(|e| e.ok().map(|entry| entry.path()))
                    .filter(|p| p.is_dir())
                    .collect();
                versions.sort();
                versions.reverse();
                for ver_dir in versions {
                    let candidate = ver_dir.join(arch_dir).join("rc.exe");
                    if candidate.is_file() {
                        return Some((candidate, RcKind::MsvcRc));
                    }
                }
            }
        }
    }

    None
}

fn find_in_path(name: &str) -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
