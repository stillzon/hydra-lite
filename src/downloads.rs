use anyhow::{anyhow, Result};
use futures_util::StreamExt;
use librqbit::{AddTorrent, AddTorrentOptions, AddTorrentResponse, Session, SessionOptions};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DlStatus {
    Downloading,
    Paused,
    Completed,
    Extracting,
    Extracted(String),
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct DlTask {
    pub id: u64,
    pub title: String,
    pub source_name: String,
    pub uri: String,
    pub save_dir: String,
    pub save_path: String,
    pub is_torrent: bool,
    pub torrent_id: Option<usize>,
    pub downloaded: u64,
    pub total: Option<u64>,
    pub speed_bps: f64,
    pub peers: usize,
    pub status: DlStatus,
}

#[derive(Debug, Clone)]
pub enum DlEvent {
    Attached { id: u64, torrent_id: usize },
    FilePath { id: u64, path: String },
    Progress { id: u64, downloaded: u64, total: Option<u64>, speed_bps: f64, peers: usize },
    Paused { id: u64 },
    Finished { id: u64, save_path: String },
    Failed { id: u64, error: String },
}

pub fn is_working_uri(uri: &str) -> bool {
    let l = uri.trim().to_lowercase();
    if l.is_empty() {
        return false;
    }
    if l.starts_with("magnet:") || l.ends_with(".torrent") {
        return true;
    }
    if l.contains("pixeldrain.com/u/") || l.contains("pixeldrain.com/api/file/") {
        return true;
    }
    let blocked = [
        "datanodes.to",
        "buzzheavier.com",
        "gofile.io",
        "vikingfile.com",
        "akirabox.com",
        "akirabox.to",
        "filekeeper.net",
        "datavaults.co",
        "rootz.so",
        "1fichier.com",
        "qiwi.gg",
        "multiup.io",
        "fileq.net",
    ];
    if blocked.iter().any(|h| l.contains(h)) {
        return false;
    }
    let no_query = l.split('?').next().unwrap_or(&l);
    no_query.ends_with(".zip")
        || no_query.ends_with(".rar")
        || no_query.ends_with(".7z")
        || no_query.ends_with(".iso")
        || no_query.ends_with(".exe")
        || no_query.ends_with(".tar.gz")
}

#[derive(Clone)]
pub struct DownloadEngine {
    session: Arc<Mutex<Option<Arc<Session>>>>,
    http_cancels: Arc<Mutex<HashMap<u64, Arc<AtomicBool>>>>,
}

impl DownloadEngine {
    pub fn new() -> Self {
        Self {
            session: Arc::new(Mutex::new(None)),
            http_cancels: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    async fn get_session(&self, dir: &str) -> Result<Arc<Session>> {
        let mut guard = self.session.lock().await;
        if let Some(s) = guard.as_ref() {
            return Ok(s.clone());
        }
        let path = PathBuf::from(dir);
        tokio::fs::create_dir_all(&path).await?;
        let opts = SessionOptions {
            fastresume: true,
            ..Default::default()
        };
        let s = Session::new_with_opts(path, opts)
            .await
            .map_err(|e| anyhow!("{}", e))?;
        *guard = Some(s.clone());
        Ok(s)
    }

    pub async fn start_torrent(
        &self,
        id: u64,
        uri: String,
        dir: String,
        tx: tokio::sync::mpsc::UnboundedSender<DlEvent>,
    ) {
        let sess = match self.get_session(&dir).await {
            Ok(s) => s,
            Err(e) => {
                let _ = tx.send(DlEvent::Failed { id, error: e.to_string() });
                return;
            }
        };
        let _ = tokio::fs::create_dir_all(&dir).await;
        let opts = AddTorrentOptions {
            overwrite: true,
            output_folder: Some(dir.clone()),
            ..Default::default()
        };
        let resp = match sess.add_torrent(AddTorrent::from_url(uri), Some(opts)).await {
            Ok(r) => r,
            Err(e) => {
                let _ = tx.send(DlEvent::Failed { id, error: e.to_string() });
                return;
            }
        };
        let (tid, handle) = match resp {
            AddTorrentResponse::Added(t, h) | AddTorrentResponse::AlreadyManaged(t, h) => (t, h),
            AddTorrentResponse::ListOnly(_) => return,
        };
        let _ = tx.send(DlEvent::Attached { id, torrent_id: tid });

        loop {
            tokio::time::sleep(Duration::from_millis(800)).await;
            let stats = handle.stats();
            let (speed_bps, peers) = if let Some(live) = &stats.live {
                (live.download_speed.mbps * 1_048_576.0, live.snapshot.peer_stats.live as usize)
            } else {
                (0.0, 0)
            };
            let total = if stats.total_bytes > 0 { Some(stats.total_bytes) } else { None };
            let _ = tx.send(DlEvent::Progress {
                id,
                downloaded: stats.progress_bytes,
                total,
                speed_bps,
                peers,
            });
            if stats.finished {
                let _ = tx.send(DlEvent::Finished { id, save_path: dir });
                break;
            }
            if let Some(err) = stats.error {
                let _ = tx.send(DlEvent::Failed { id, error: err });
                break;
            }
        }
    }

    pub async fn start_http(
        &self,
        id: u64,
        title: String,
        uri: String,
        dir: String,
        existing_file: Option<String>,
        resume_from: u64,
        tx: tokio::sync::mpsc::UnboundedSender<DlEvent>,
    ) {
        let cancel = Arc::new(AtomicBool::new(false));
        {
            self.http_cancels.lock().await.insert(id, cancel.clone());
        }

        let client = reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let resolved_url = resolve_direct_url(&uri);
        let mut req = client.get(&resolved_url).header("Referer", &uri);
        let mut start_offset = 0u64;
        if resume_from > 0 {
            if let Some(ref ef) = existing_file {
                if let Ok(meta) = tokio::fs::metadata(ef).await {
                    if meta.len() > 0 {
                        start_offset = meta.len();
                        req = req.header("Range", format!("bytes={}-", start_offset));
                    }
                }
            }
        }

        let resp = match req.send().await {
            Ok(r) if r.status().is_success() || r.status().as_u16() == 206 => r,
            Ok(r) => {
                self.http_cancels.lock().await.remove(&id);
                let _ = tx.send(DlEvent::Failed {
                    id,
                    error: format!("HTTP {}", r.status()),
                });
                return;
            }
            Err(e) => {
                self.http_cancels.lock().await.remove(&id);
                let _ = tx.send(DlEvent::Failed { id, error: e.to_string() });
                return;
            }
        };

        let is_partial = resp.status().as_u16() == 206;
        if !is_partial {
            start_offset = 0;
        }

        let ct = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();
        if ct.contains("text/html") {
            self.http_cancels.lock().await.remove(&id);
            let _ = tx.send(DlEvent::Failed {
                id,
                error: "Server returned HTML instead of file".to_string(),
            });
            return;
        }

        let cd_name = resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_disposition);
        let total = resp.content_length().map(|c| c + start_offset);
        let dir_path = PathBuf::from(&dir);
        if let Err(e) = tokio::fs::create_dir_all(&dir_path).await {
            self.http_cancels.lock().await.remove(&id);
            let _ = tx.send(DlEvent::Failed { id, error: e.to_string() });
            return;
        }

        let dest = if is_partial && existing_file.is_some() {
            PathBuf::from(existing_file.unwrap())
        } else {
            let ext = if ct.contains("rar") {
                "rar"
            } else if ct.contains("7z") {
                "7z"
            } else {
                "zip"
            };
            let fname = cd_name
                .or_else(|| {
                    resolved_url
                        .split('/')
                        .last()
                        .and_then(|s| s.split('?').next())
                        .filter(|s| !s.is_empty() && s.contains('.'))
                        .map(sanitize_name)
                })
                .unwrap_or_else(|| format!("{}.{}", sanitize_name(&title), ext));
            dir_path.join(fname)
        };

        let _ = tx.send(DlEvent::FilePath {
            id,
            path: dest.display().to_string(),
        });

        let mut file = match if is_partial {
            tokio::fs::OpenOptions::new().create(true).append(true).open(&dest).await
        } else {
            tokio::fs::File::create(&dest).await
        } {
            Ok(f) => f,
            Err(e) => {
                self.http_cancels.lock().await.remove(&id);
                let _ = tx.send(DlEvent::Failed { id, error: e.to_string() });
                return;
            }
        };

        let mut stream = resp.bytes_stream();
        let mut downloaded = start_offset;
        let mut session_bytes = 0u64;
        let start = Instant::now();
        let mut last = Instant::now();

        while let Some(chunk) = stream.next().await {
            if cancel.load(Ordering::Relaxed) {
                let _ = file.flush().await;
                self.http_cancels.lock().await.remove(&id);
                let _ = tx.send(DlEvent::Paused { id });
                return;
            }
            match chunk {
                Ok(b) => {
                    if let Err(e) = file.write_all(&b).await {
                        self.http_cancels.lock().await.remove(&id);
                        let _ = tx.send(DlEvent::Failed { id, error: e.to_string() });
                        return;
                    }
                    downloaded += b.len() as u64;
                    session_bytes += b.len() as u64;
                    if last.elapsed().as_millis() >= 300 {
                        let spd = session_bytes as f64 / start.elapsed().as_secs_f64().max(0.01);
                        let _ = tx.send(DlEvent::Progress {
                            id,
                            downloaded,
                            total,
                            speed_bps: spd,
                            peers: 0,
                        });
                        last = Instant::now();
                    }
                }
                Err(e) => {
                    self.http_cancels.lock().await.remove(&id);
                    let _ = tx.send(DlEvent::Failed { id, error: e.to_string() });
                    return;
                }
            }
        }
        let _ = file.flush().await;
        self.http_cancels.lock().await.remove(&id);
        let _ = tx.send(DlEvent::Progress {
            id,
            downloaded,
            total: total.or(Some(downloaded)),
            speed_bps: 0.0,
            peers: 0,
        });
        let _ = tx.send(DlEvent::Finished {
            id,
            save_path: dest.display().to_string(),
        });
    }

    pub async fn pause_http(&self, id: u64) {
        if let Some(flag) = self.http_cancels.lock().await.get(&id) {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub async fn pause(&self, tid: usize) {
        if let Some(sess) = self.session.lock().await.as_ref() {
            if let Some(h) = sess.get(tid.into()) {
                let _ = sess.pause(&h).await;
            }
        }
    }

    pub async fn resume(&self, tid: usize) {
        if let Some(sess) = self.session.lock().await.as_ref() {
            if let Some(h) = sess.get(tid.into()) {
                let _ = sess.unpause(&h).await;
            }
        }
    }

    pub async fn remove(&self, tid: usize, delete_files: bool) {
        if let Some(sess) = self.session.lock().await.as_ref() {
            let _ = sess.delete(tid.into(), delete_files).await;
        }
    }

    pub async fn stop_and_delete_http(&self, id: u64, file_path: String, save_dir: String) {
        self.pause_http(id).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        if !file_path.is_empty() && file_path != save_dir {
            let p = Path::new(&file_path);
            if p.is_file() {
                let _ = tokio::fs::remove_file(p).await;
            } else if p.is_dir() {
                let _ = tokio::fs::remove_dir_all(p).await;
            }
        }
    }
}

fn resolve_direct_url(uri: &str) -> String {
    let lower = uri.to_lowercase();
    if lower.contains("pixeldrain.com/u/") {
        if let Some(id) = uri.split("/u/").nth(1).and_then(|s| s.split(&['/', '?', '#'][..]).next()) {
            if !id.is_empty() {
                return format!("https://pixeldrain.com/api/file/{}?download", id);
            }
        }
    }
    uri.to_string()
}

fn parse_content_disposition(hdr: &str) -> Option<String> {
    for part in hdr.split(';') {
        let t = part.trim();
        if let Some(rest) = t.strip_prefix("filename=") {
            let cleaned = rest.trim_matches('"').trim_matches('\'').trim();
            if !cleaned.is_empty() {
                return Some(sanitize_name(cleaned));
            }
        }
    }
    None
}

pub fn hoster_label(uri: &str) -> String {
    if uri.starts_with("magnet:") || uri.ends_with(".torrent") {
        return "Torrent".to_string();
    }
    if uri.to_lowercase().contains("pixeldrain.com") {
        return "PixelDrain".to_string();
    }
    "Direct".to_string()
}

pub fn is_archive(path: &str) -> bool {
    let l = path.to_lowercase();
    l.ends_with(".zip") || l.ends_with(".rar") || l.ends_with(".7z")
}

pub async fn extract_archive(path: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let src = Path::new(&path);
        if !src.exists() {
            return Err("Archive not found".to_string());
        }
        let out = src.with_extension("");
        let _ = std::fs::create_dir_all(&out);
        #[cfg(target_os = "windows")]
        let bin = "7z.exe";
        #[cfg(not(target_os = "windows"))]
        let bin = if Path::new("/opt/Hydra/resources/7zzs").exists() {
            "/opt/Hydra/resources/7zzs"
        } else {
            "7z"
        };
        let ok = Command::new(bin)
            .arg("x")
            .arg("-y")
            .arg(format!("-o{}", out.display()))
            .arg(&path)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            Ok(out.display().to_string())
        } else {
            Err("7zzs failed".to_string())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn sanitize_name(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect();
    if s.trim().is_empty() {
        "file".to_string()
    } else {
        s.trim().chars().take(100).collect()
    }
}
