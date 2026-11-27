use crate::downloads::is_working_uri;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct SourceRelease {
    pub title: String,
    pub uris: Vec<String>,
    #[serde(default, alias = "uploadDate")]
    pub upload_date: Option<String>,
    #[serde(default, alias = "fileSize")]
    pub file_size: Option<String>,
    #[serde(default)]
    pub source_name: String,
}

#[derive(Debug, Deserialize)]
struct Payload {
    #[serde(default)]
    name: String,
    #[serde(default)]
    downloads: Vec<Item>,
}

#[derive(Debug, Deserialize)]
struct Item {
    #[serde(default)]
    title: String,
    #[serde(default)]
    uris: Vec<String>,
    #[serde(default, alias = "uploadDate")]
    upload_date: Option<String>,
    #[serde(default, alias = "fileSize")]
    file_size: Option<String>,
}

pub fn cache_path(dir: &PathBuf) -> PathBuf {
    dir.join("sources-cache.json")
}

fn filter_working(items: Vec<SourceRelease>) -> Vec<SourceRelease> {
    items
        .into_iter()
        .filter_map(|mut r| {
            r.uris.retain(|u| is_working_uri(u));
            if r.uris.is_empty() {
                None
            } else {
                Some(r)
            }
        })
        .collect()
}

pub fn load_cached(dir: &PathBuf) -> Vec<SourceRelease> {
    let p = cache_path(dir);
    if let Ok(raw) = std::fs::read_to_string(p) {
        if let Ok(items) = serde_json::from_str::<Vec<SourceRelease>>(&raw) {
            return filter_working(items);
        }
    }
    Vec::new()
}

pub async fn sync_all(sources: Vec<Value>, dir: PathBuf) -> (Vec<SourceRelease>, usize) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36")
        .build()
        .unwrap_or_else(|_| reqwest::Client::new());

    let mut handles = Vec::new();
    for s in sources {
        let Some(url) = s.get("url").and_then(|v| v.as_str()).map(String::from) else {
            continue;
        };
        let name = s
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let c = client.clone();
        handles.push(tokio::spawn(async move {
            let resp = c.get(&url).send().await.ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let payload: Payload = resp.json().await.ok()?;
            let sname = if !name.is_empty() { name } else { payload.name };
            Some(
                payload
                    .downloads
                    .into_iter()
                    .filter_map(|i| {
                        let uris: Vec<String> = i.uris.into_iter().filter(|u| is_working_uri(u)).collect();
                        if uris.is_empty() {
                            return None;
                        }
                        Some(SourceRelease {
                            title: i.title,
                            uris,
                            upload_date: i.upload_date,
                            file_size: i.file_size,
                            source_name: sname.clone(),
                        })
                    })
                    .collect::<Vec<_>>(),
            )
        }));
    }

    let mut all = Vec::new();
    let mut ok_sources = 0usize;
    for h in handles {
        if let Ok(Some(mut list)) = h.await {
            ok_sources += 1;
            all.append(&mut list);
        }
    }

    if !all.is_empty() {
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(json) = serde_json::to_string(&all) {
            let _ = std::fs::write(cache_path(&dir), json);
        }
    }

    (all, ok_sources)
}

pub fn search_all<'a>(releases: &'a [SourceRelease], query: &str) -> Vec<&'a SourceRelease> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return releases.iter().collect();
    }
    let tokens: Vec<&str> = q
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| t.len() >= 2)
        .collect();
    if tokens.is_empty() {
        return releases
            .iter()
            .filter(|r| r.title.to_lowercase().contains(&q))
            .collect();
    }
    releases
        .iter()
        .filter(|r| {
            let t = r.title.to_lowercase();
            let s = r.source_name.to_lowercase();
            tokens.iter().all(|tok| t.contains(tok) || s.contains(tok))
        })
        .collect()
}

pub fn search<'a>(releases: &'a [SourceRelease], query: &str, limit: usize) -> Vec<&'a SourceRelease> {
    search_all(releases, query).into_iter().take(limit).collect()
}
