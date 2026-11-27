use anyhow::{anyhow, Context, Result};
use rusty_leveldb::{LdbIterator, Options, DB};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct StoreData {
    pub sublevels: HashMap<String, HashMap<String, Value>>,
}

pub fn data_dir() -> PathBuf {
    let dir = dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("hydra-lite");
    let _ = fs::create_dir_all(&dir);
    dir
}

pub fn hydra_source_db() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("hydralauncher")
        .join("hydra-db")
}

fn copy_dir_no_lock(src: &Path, dst: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        if entry.file_name() == "LOCK" {
            continue;
        }
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_no_lock(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn write_private(path: &Path, data: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, data)?;
    #[cfg(unix)]
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    Ok(())
}

impl StoreData {
    pub fn load_or_fresh() -> Self {
        let dir = data_dir();
        let p = dir.join("db.json");
        if p.exists() {
            if let Ok(raw) = fs::read_to_string(&p) {
                if let Ok(mut store) = serde_json::from_str::<StoreData>(&raw) {
                    let auth_p = dir.join("auth.json");
                    if auth_p.exists() {
                        if let Ok(araw) = fs::read_to_string(&auth_p) {
                            if let Ok(aval) = serde_json::from_str::<Value>(&araw) {
                                store
                                    .sublevels
                                    .entry("root".to_string())
                                    .or_default()
                                    .insert("auth".to_string(), aval);
                            }
                        }
                    }
                    store.sublevels.remove("themes");
                    store.sublevels.remove("gameShopCache");
                    store.sublevels.remove("gameStatsAssets");
                    return store;
                }
            }
        }
        Self::default()
    }

    pub fn migrate_from_hydra() -> Result<Self> {
        let src = hydra_source_db();
        if !src.exists() {
            return Err(anyhow!("Hydra DB not found at {}", src.display()));
        }
        let tmp = std::env::temp_dir().join(format!("hydra-lite-ldb-{}", std::process::id()));
        if tmp.exists() {
            let _ = fs::remove_dir_all(&tmp);
        }
        copy_dir_no_lock(&src, &tmp).context("copy hydra-db")?;

        let mut opts = Options::default();
        opts.create_if_missing = false;
        let mut db = DB::open(&tmp, opts).context("open leveldb")?;

        let mut store = StoreData::default();
        let mut iter = db.new_iter()?;
        let mut k = Vec::new();
        let mut v = Vec::new();

        while iter.advance() {
            iter.current(&mut k, &mut v);
            let key_str = String::from_utf8_lossy(&k).to_string();
            let val_str = String::from_utf8_lossy(&v).to_string();

            let (sub, skey) = if let Some(rest) = key_str.strip_prefix('!') {
                if let Some(pos) = rest.find('!') {
                    (rest[..pos].to_string(), rest[pos + 1..].to_string())
                } else {
                    ("root".to_string(), key_str)
                }
            } else {
                ("root".to_string(), key_str)
            };

            let parsed = serde_json::from_str::<Value>(&val_str)
                .unwrap_or_else(|_| Value::String(val_str));
            store.sublevels.entry(sub).or_default().insert(skey, parsed);
        }

        drop(iter);
        drop(db);
        let _ = fs::remove_dir_all(&tmp);

        store.sublevels.remove("themes");
        store.sublevels.remove("gameShopCache");
        store.sublevels.remove("gameStatsAssets");
        store.save()?;
        Ok(store)
    }

    pub fn save(&self) -> Result<()> {
        let mut clean = self.clone();
        let auth_val = clean
            .sublevels
            .get_mut("root")
            .and_then(|r| r.remove("auth"));

        let json_str = serde_json::to_string(&clean)?;
        let dir = data_dir();
        fs::create_dir_all(&dir)?;
        fs::write(dir.join("db.json"), &json_str)?;
        if let Some(ref auth) = auth_val {
            let auth_str = serde_json::to_string(auth)?;
            write_private(&dir.join("auth.json"), &auth_str)?;
        } else {
            let auth_p = dir.join("auth.json");
            if auth_p.exists() {
                let _ = fs::remove_file(auth_p);
            }
        }
        Ok(())
    }

    pub fn sub_name(name: Option<&str>) -> &str {
        match name {
            Some(s) if !s.is_empty() => s,
            _ => "root",
        }
    }

    pub fn get(&self, sub: Option<&str>, key: &str) -> Option<Value> {
        self.sublevels
            .get(Self::sub_name(sub))
            .and_then(|m| m.get(key))
            .cloned()
    }

    pub fn put(&mut self, sub: Option<&str>, key: &str, val: Value) {
        self.sublevels
            .entry(Self::sub_name(sub).to_string())
            .or_default()
            .insert(key.to_string(), val);
    }

    pub fn del(&mut self, sub: Option<&str>, key: &str) {
        if let Some(m) = self.sublevels.get_mut(Self::sub_name(sub)) {
            m.remove(key);
        }
    }

    pub fn values(&self, sub: Option<&str>) -> Vec<Value> {
        self.sublevels
            .get(Self::sub_name(sub))
            .map(|m| m.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn iterator(&self, sub: Option<&str>) -> Vec<(String, Value)> {
        self.sublevels
            .get(Self::sub_name(sub))
            .map(|m| m.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default()
    }

    pub fn get_preferences(&self) -> Value {
        self.get(None, "userPreferences")
            .unwrap_or_else(|| json!({}))
    }

    pub fn get_downloads_path(&self) -> String {
        self.get_preferences()
            .get("downloadsPath")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(String::from)
            .unwrap_or_else(|| {
                dirs::download_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join("HydraGames")
                    .display()
                    .to_string()
            })
    }

    pub fn screen_size(&self) -> (i32, i32) {
        let s = self.get(None, "screenState");
        let w = s
            .as_ref()
            .and_then(|v| v.get("width"))
            .and_then(|v| v.as_i64())
            .unwrap_or(1360)
            .clamp(960, 1920) as i32;
        let h = s
            .as_ref()
            .and_then(|v| v.get("height"))
            .and_then(|v| v.as_i64())
            .unwrap_or(860)
            .clamp(640, 1200) as i32;
        (w, h)
    }

    pub fn build_library(&self, mode: &str) -> Vec<Value> {
        let games = self.iterator(Some("games"));
        let assets = self.sublevels.get("gameShopAssets");
        let downloads = self.sublevels.get("downloads");

        let mut out = Vec::new();
        for (key, gval) in games {
            let Some(gobj) = gval.as_object() else {
                continue;
            };
            if gobj.get("isDeleted").and_then(|v| v.as_bool()).unwrap_or(false) {
                continue;
            }
            let is_hidden = gobj
                .get("visibility")
                .and_then(|v| v.as_str())
                .map(|s| s == "hidden")
                .unwrap_or(false);
            if mode == "visible" && is_hidden {
                continue;
            }
            if mode == "hidden" && !is_hidden {
                continue;
            }

            let mut merged = Map::new();
            merged.insert("id".to_string(), Value::String(key.clone()));
            for (k, v) in gobj {
                merged.insert(k.clone(), v.clone());
            }

            let dl = downloads.and_then(|d| d.get(&key)).cloned().unwrap_or(Value::Null);
            merged.insert("download".to_string(), dl);

            if let Some(asset_val) = assets.and_then(|a| a.get(&key)) {
                if let Some(aobj) = asset_val.as_object() {
                    for (ak, av) in aobj {
                        if ak != "updatedAt" && !av.is_null() {
                            merged.insert(ak.clone(), av.clone());
                        }
                    }
                }
            }

            if let Some(s) = gobj.get("shop") {
                merged.insert("shop".to_string(), s.clone());
            }
            if let Some(oid) = gobj.get("objectId") {
                merged.insert("objectId".to_string(), oid.clone());
            }
            if !merged.contains_key("unlockedAchievementCount") {
                merged.insert("unlockedAchievementCount".to_string(), json!(0));
            }
            if !merged.contains_key("achievementCount") {
                merged.insert("achievementCount".to_string(), json!(0));
            }
            out.push(Value::Object(merged));
        }
        out
    }
}
