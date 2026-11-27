use anyhow::{anyhow, Result};
use serde_json::Value;
#[cfg(target_os = "linux")]
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtonVersion {
    pub name: String,
    pub path: String,
}

#[cfg(target_os = "linux")]
pub fn discover_protons(default_path: &str) -> Vec<ProtonVersion> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    let mut try_add = |p: PathBuf| {
        if !p.is_dir() || !p.join("proton").exists() {
            return;
        }
        let canon = std::fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if !seen.insert(canon) {
            return;
        }
        let name = p
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("Proton")
            .to_string();
        out.push(ProtonVersion {
            name,
            path: p.display().to_string(),
        });
    };

    if !default_path.trim().is_empty() {
        try_add(PathBuf::from(default_path.trim()));
    }

    let mut roots: Vec<PathBuf> = Vec::new();
    if let Some(home) = dirs::home_dir() {
        roots.push(home.join(".local/share/Steam/steamapps/common"));
        roots.push(home.join(".local/share/Steam/compatibilitytools.d"));
        roots.push(home.join(".steam/root/steamapps/common"));
        roots.push(home.join(".steam/root/compatibilitytools.d"));
        let vdf = home.join(".local/share/Steam/steamapps/libraryfolders.vdf");
        if let Ok(raw) = std::fs::read_to_string(vdf) {
            for line in raw.lines() {
                let t = line.trim();
                if t.starts_with("\"path\"") {
                    let parts: Vec<&str> = t.split('"').collect();
                    if parts.len() >= 4 {
                        roots.push(PathBuf::from(parts[3]).join("steamapps/common"));
                    }
                }
            }
        }
    }
    roots.push(PathBuf::from("/usr/share/steam/compatibilitytools.d"));

    for r in roots {
        if let Ok(entries) = std::fs::read_dir(r) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.is_dir() && p.join("proton").exists() {
                    try_add(p);
                }
            }
        }
    }

    out
}

#[cfg(not(target_os = "linux"))]
pub fn discover_protons(_default_path: &str) -> Vec<ProtonVersion> {
    Vec::new()
}

#[cfg(target_os = "linux")]
pub fn pick_folder(initial: &str) -> Option<String> {
    let fallback = dirs::download_dir().unwrap_or_else(|| PathBuf::from("."));
    let start = if !initial.trim().is_empty() && Path::new(initial).exists() {
        initial.to_string()
    } else {
        fallback.display().to_string()
    };
    if which_exists("kdialog") {
        if let Ok(o) = Command::new("kdialog")
            .arg("--getexistingdirectory")
            .arg(&start)
            .output()
        {
            if o.status.success() {
                let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
        return None;
    }
    if which_exists("zenity") {
        if let Ok(o) = Command::new("zenity")
            .arg("--file-selection")
            .arg("--directory")
            .arg(format!("--filename={}/", start.trim_end_matches('/')))
            .output()
        {
            if o.status.success() {
                let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
                if !s.is_empty() {
                    return Some(s);
                }
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
pub fn pick_folder(initial: &str) -> Option<String> {
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms; $f = New-Object System.Windows.Forms.FolderBrowserDialog; $f.SelectedPath = '{}'; if ($f.ShowDialog() -eq 'OK') {{ Write-Output $f.SelectedPath }}",
        initial.replace('\'', "''")
    );
    if let Ok(o) = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .output()
    {
        if o.status.success() {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !s.is_empty() {
                return Some(s);
            }
        }
    }
    None
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn pick_folder(_initial: &str) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
pub fn which_exists(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

#[cfg(target_os = "windows")]
pub fn open_external(target: &str) -> Result<()> {
    Command::new("cmd").args(["/C", "start", "", target]).spawn()?;
    Ok(())
}

#[cfg(not(target_os = "windows"))]
pub fn open_external(target: &str) -> Result<()> {
    Command::new("xdg-open").arg(target).spawn()?;
    Ok(())
}

#[cfg(target_os = "windows")]
pub fn register_auth_protocol() {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return,
    };
    let exe_str = exe.display().to_string();
    let cmd_val = format!("\"{}\" \"%1\"", exe_str);
    let _ = Command::new("reg")
        .args([
            "add",
            r"HKCU\Software\Classes\hydralauncher",
            "/ve",
            "/d",
            "URL:Hydra Protocol",
            "/f",
        ])
        .output();
    let _ = Command::new("reg")
        .args([
            "add",
            r"HKCU\Software\Classes\hydralauncher",
            "/v",
            "URL Protocol",
            "/d",
            "",
            "/f",
        ])
        .output();
    let _ = Command::new("reg")
        .args([
            "add",
            r"HKCU\Software\Classes\hydralauncher\shell\open\command",
            "/ve",
            "/d",
            &cmd_val,
            "/f",
        ])
        .output();
}

#[cfg(target_os = "linux")]
pub fn register_auth_protocol() {
    let exe = std::env::var("APPIMAGE")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::current_exe().ok());
    let Some(exe_path) = exe else {
        return;
    };
    let Some(data_home) = dirs::data_dir() else {
        return;
    };
    let apps_dir = data_home.join("applications");
    let _ = std::fs::create_dir_all(&apps_dir);
    let desktop_path = apps_dir.join("hydra-lite-auth.desktop");
    let content = format!(
        "[Desktop Entry]\nType=Application\nName=Hydra Lite Auth\nExec=\"{}\" %u\nTerminal=false\nNoDisplay=true\nMimeType=x-scheme-handler/hydralauncher;x-scheme-handler/hydra-lite;\n",
        exe_path.display()
    );
    if std::fs::write(&desktop_path, content).is_ok() {
        let _ = Command::new("xdg-mime")
            .args([
                "default",
                "hydra-lite-auth.desktop",
                "x-scheme-handler/hydralauncher",
            ])
            .output();
        let _ = Command::new("xdg-mime")
            .args([
                "default",
                "hydra-lite-auth.desktop",
                "x-scheme-handler/hydra-lite",
            ])
            .output();
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn register_auth_protocol() {}

pub fn launch_game(game: &Value, prefs: &Value) -> Result<String> {
    let title = game
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("Game")
        .to_string();
    let exe = game
        .get("executablePath")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("No executable path configured for {}", title))?;

    if !Path::new(exe).exists() {
        return Err(anyhow!("Executable not found: {}", exe));
    }

    let mut argv = Vec::new();
    #[cfg(target_os = "linux")]
    let is_exe = exe.to_lowercase().ends_with(".exe");

    #[cfg(target_os = "linux")]
    {
        let use_gamemode = game
            .get("autoRunGamemode")
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| prefs.get("autoRunGamemode").and_then(|v| v.as_bool()).unwrap_or(false));
        if use_gamemode && which_exists("gamemoderun") {
            argv.push("gamemoderun".to_string());
        }
        if is_exe {
            let umu = if Path::new("/opt/Hydra/resources/umu-run").exists() {
                "/opt/Hydra/resources/umu-run".to_string()
            } else {
                "umu-run".to_string()
            };
            argv.push(umu);
        }
    }

    argv.push(exe.to_string());
    if let Some(opts) = game.get("launchOptions").and_then(|v| v.as_str()) {
        for a in opts.split_whitespace() {
            argv.push(a.to_string());
        }
    }

    let mut cmd = Command::new(&argv[0]);
    for a in &argv[1..] {
        cmd.arg(a);
    }

    #[cfg(target_os = "linux")]
    if is_exe {
        if let Some(proton) = game
            .get("protonPath")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| prefs.get("defaultProtonPath").and_then(|v| v.as_str()))
        {
            cmd.env("PROTONPATH", proton);
        }
        if let Some(prefix) = game
            .get("winePrefixPath")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .or_else(|| prefs.get("defaultWinePrefixPath").and_then(|v| v.as_str()))
        {
            cmd.env("WINEPREFIX", prefix);
        }
        if let Some(oid) = game.get("objectId").and_then(|v| v.as_str()) {
            cmd.env("GAMEID", format!("umu-{}", oid));
        }
    }

    #[cfg(not(target_os = "linux"))]
    let _ = prefs;

    if let Some(parent) = Path::new(exe).parent() {
        cmd.current_dir(parent);
    }
    cmd.spawn()?;
    Ok(format!("Launched {}", title))
}
