use crate::db::data_dir;
use crate::downloads::sanitize_name;
use image::imageops::FilterType;
use std::collections::HashSet;
use std::io::Cursor;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Semaphore};

#[derive(Clone)]
pub struct ImageFetcher {
    client: reqwest::Client,
    sem: Arc<Semaphore>,
    cache_dir: PathBuf,
    in_flight: Arc<std::sync::Mutex<HashSet<String>>>,
}

fn max_width_for_key(key: &str) -> u32 {
    if key == "avatar" || key.starts_with("friend:") || key.starts_with("pavatar:") {
        88
    } else if key.starts_with("shot:") {
        220
    } else if key.starts_with("card:") || key.starts_with("cover:") || key.starts_with("pgame:") || key.starts_with("dlcover:") {
        360
    } else if key.starts_with("hero:") || key.starts_with("banner:") {
        820
    } else {
        920
    }
}

fn process_image(raw: &[u8], max_w: u32) -> Option<Vec<u8>> {
    if raw.len() <= 75_000 && raw.len() > 2 && raw[0] == 0xFF && raw[1] == 0xD8 {
        return Some(raw.to_vec());
    }
    let img = image::load_from_memory(raw).ok()?;
    let resized = if img.width() > max_w {
        let new_h = ((img.height() as u64 * max_w as u64) / img.width().max(1) as u64).max(1) as u32;
        img.resize(max_w, new_h, FilterType::Triangle)
    } else {
        img
    };
    let rgb = resized.to_rgb8();
    let mut out = Cursor::new(Vec::with_capacity(24 * 1024));
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 80);
    enc.encode_image(&rgb).ok()?;
    Some(out.into_inner())
}

async fn fetch_bytes(client: &reqwest::Client, url: &str) -> Option<Vec<u8>> {
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    if bytes.len() > 64 {
        Some(bytes.to_vec())
    } else {
        None
    }
}

impl ImageFetcher {
    pub fn new_fast() -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(4))
            .timeout(Duration::from_secs(6))
            .pool_max_idle_per_host(14)
            .pool_idle_timeout(Duration::from_secs(15))
            .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        let cache_dir = data_dir().join("covers_v2");
        let _ = std::fs::create_dir_all(&cache_dir);
        Self {
            client,
            sem: Arc::new(Semaphore::new(14)),
            cache_dir,
            in_flight: Arc::new(std::sync::Mutex::new(HashSet::new())),
        }
    }

    pub fn cached_path(&self, key: &str) -> Option<PathBuf> {
        let p = self.file_path(key);
        if p.exists() && std::fs::metadata(&p).map(|m| m.len() > 64).unwrap_or(false) {
            Some(p)
        } else {
            None
        }
    }

    fn file_path(&self, key: &str) -> PathBuf {
        self.cache_dir.join(format!("{}.jpg", sanitize_name(key)))
    }

    pub fn ensure(
        &self,
        rt: &tokio::runtime::Runtime,
        key: String,
        url: String,
        fallback_url: Option<String>,
        notify_tx: mpsc::UnboundedSender<(String, PathBuf)>,
    ) -> Option<PathBuf> {
        if url.is_empty() && fallback_url.as_deref().unwrap_or("").is_empty() {
            return None;
        }
        if let Some(p) = self.cached_path(&key) {
            return Some(p);
        }
        {
            let mut guard = self.in_flight.lock().unwrap();
            if !guard.insert(key.clone()) {
                return None;
            }
        }
        let client = self.client.clone();
        let sem = self.sem.clone();
        let dest = self.file_path(&key);
        let in_flight = self.in_flight.clone();
        let max_w = max_width_for_key(&key);
        rt.spawn(async move {
            let _permit = sem.acquire_owned().await;
            let raw = if !url.is_empty() {
                match fetch_bytes(&client, &url).await {
                    Some(b) => Some(b),
                    None => match fallback_url {
                        Some(ref fb) if !fb.is_empty() && fb != &url => fetch_bytes(&client, fb).await,
                        _ => None,
                    },
                }
            } else if let Some(ref fb) = fallback_url {
                fetch_bytes(&client, fb).await
            } else {
                None
            };

            if let Some(bytes) = raw {
                let final_bytes = tokio::task::spawn_blocking(move || {
                    process_image(&bytes, max_w).unwrap_or(bytes)
                })
                .await
                .unwrap_or_default();
                if final_bytes.len() > 64 {
                    let tmp = dest.with_extension("tmp");
                    if tokio::fs::write(&tmp, &final_bytes).await.is_ok()
                        && tokio::fs::rename(&tmp, &dest).await.is_ok()
                    {
                        let _ = notify_tx.send((key.clone(), dest));
                    }
                }
            }
            in_flight.lock().unwrap().remove(&key);
        });
        None
    }
}
