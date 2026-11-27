fn main() {
    println!("cargo:rerun-if-changed=assets/hydra-lite.ico");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "windows" {
        return;
    }
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let manifest_dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let ico = manifest_dir.join("assets").join("hydra-lite.ico");
    if !ico.exists() {
        return;
    }
    let ico_escaped = ico.to_string_lossy().replace('\\', "\\\\");
    let rc_path = out_dir.join("hydra_lite.rc");
    let _ = std::fs::write(&rc_path, format!("1 ICON \"{}\"\n", ico_escaped));
    let res_path = out_dir.join("hydra_lite.res");
    let target_env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    let ok = if target_env == "gnu" {
        let windres = if std::process::Command::new("x86_64-w64-mingw32-windres")
            .arg("--version")
            .output()
            .is_ok()
        {
            "x86_64-w64-mingw32-windres"
        } else {
            "windres"
        };
        std::process::Command::new(windres)
            .args([
                rc_path.to_str().unwrap(),
                "-O",
                "coff",
                "-o",
                res_path.to_str().unwrap(),
            ])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    } else {
        std::process::Command::new("rc.exe")
            .args(["/fo", res_path.to_str().unwrap(), rc_path.to_str().unwrap()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    };
    if ok {
        println!("cargo:rustc-link-arg-bin=hydra-lite={}", res_path.display());
    }
}
