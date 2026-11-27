use crate::db::StoreData;
use anyhow::{anyhow, Result};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::RwLock;

pub const HYDRA_API_BASE: &str = "https://hydra-api-us-east-1.losbroxas.org";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct CatalogueGame {
    #[serde(default)]
    pub object_id: String,
    #[serde(default)]
    pub shop: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub cover_image_url: Option<String>,
    #[serde(default)]
    pub library_image_url: Option<String>,
    #[serde(default)]
    pub library_hero_image_url: Option<String>,
}

impl CatalogueGame {
    pub fn key(&self) -> String {
        format!("{}:{}", self.shop, self.object_id)
    }

    pub fn card_url(&self) -> Option<String> {
        self.library_image_url
            .clone()
            .or_else(|| self.cover_image_url.clone())
            .or_else(|| self.library_hero_image_url.clone())
            .or_else(|| self.steam_fallback_url())
    }

    pub fn steam_fallback_url(&self) -> Option<String> {
        if self.shop == "steam" && !self.object_id.is_empty() {
            Some(format!(
                "https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/{}/header.jpg",
                self.object_id
            ))
        } else {
            None
        }
    }

    pub fn hero_url(&self) -> Option<String> {
        self.library_hero_image_url
            .clone()
            .or_else(|| self.library_image_url.clone())
            .or_else(|| self.cover_image_url.clone())
    }
}

#[derive(Debug, Clone, Default)]
pub struct CataloguePage {
    pub count: usize,
    pub games: Vec<CatalogueGame>,
}

#[derive(Debug, Clone, Default)]
pub struct ScreenshotItem {
    pub thumb_url: String,
    pub full_url: String,
}

#[derive(Debug, Clone, Default)]
pub struct GameDetailData {
    pub short_description: String,
    pub about_text: String,
    pub developers: Vec<String>,
    pub publishers: Vec<String>,
    pub release_date: String,
    pub genres: Vec<String>,
    pub screenshots: Vec<ScreenshotItem>,
    pub hero_url: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FriendItem {
    pub id: String,
    pub display_name: String,
    pub profile_image_url: Option<String>,
    pub is_online: bool,
    pub current_game: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FriendRequestItem {
    pub id: String,
    pub display_name: String,
    pub profile_image_url: Option<String>,
    pub req_type: String,
}

#[derive(Debug, Clone, Default)]
pub struct FriendsData {
    pub friends: Vec<FriendItem>,
    pub requests: Vec<FriendRequestItem>,
    pub online_count: usize,
    pub request_count: usize,
}

#[derive(Debug, Clone, Default)]
pub struct ProfileGameItem {
    pub shop: String,
    pub object_id: String,
    pub title: String,
    pub cover_url: Option<String>,
    pub hero_url: Option<String>,
    pub play_time_secs: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ProfileData {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub bio: String,
    pub profile_image_url: Option<String>,
    pub background_image_url: Option<String>,
    pub badges: Vec<String>,
    pub karma: i64,
    pub created_at: String,
    pub library_count: u64,
    pub friends_count: u64,
    pub total_playtime_secs: u64,
    pub top_genres: Vec<(String, u64)>,
    pub recent_games: Vec<ProfileGameItem>,
}

#[derive(Debug, Clone, Default)]
pub struct ChatConversation {
    pub friend_id: String,
    pub display_name: String,
    pub profile_image_url: Option<String>,
    pub last_message: String,
    pub unread_count: u64,
}

#[derive(Debug, Clone, Default)]
pub struct ChatMessageItem {
    pub seq: i64,
    pub sender_id: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Clone)]
pub struct HydraApiClient {
    client: reqwest::Client,
    store: Arc<RwLock<StoreData>>,
}

impl HydraApiClient {
    pub fn new(store: Arc<RwLock<StoreData>>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(12))
            .pool_max_idle_per_host(4)
            .pool_idle_timeout(Duration::from_secs(20))
            .user_agent("Hydra/4.4.1 (Linux; HydraLite)")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client, store }
    }

    async fn access_token(&self) -> Option<String> {
        self.store
            .read()
            .await
            .get(None, "auth")
            .and_then(|a| a.get("accessToken").and_then(|v| v.as_str()).map(String::from))
    }

    async fn refresh_token(&self) -> Option<String> {
        self.store
            .read()
            .await
            .get(None, "auth")
            .and_then(|a| a.get("refreshToken").and_then(|v| v.as_str()).map(String::from))
    }

    async fn try_refresh(&self) -> Option<String> {
        let rt = self.refresh_token().await?;
        let url = format!("{}/auth/refresh", HYDRA_API_BASE);
        let resp = self
            .client
            .post(&url)
            .json(&json!({ "refreshToken": rt }))
            .send()
            .await
            .ok()?;
        if !resp.status().is_success() {
            return None;
        }
        let body: Value = resp.json().await.ok()?;
        let new_token = body.get("accessToken")?.as_str()?.to_string();
        let expires_in = body.get("expiresIn").and_then(|v| v.as_i64()).unwrap_or(3600);
        let exp = chrono::Utc::now().timestamp_millis() + expires_in * 1000;

        let mut guard = self.store.write().await;
        let mut auth = guard.get(None, "auth").unwrap_or_else(|| json!({}));
        if let Some(obj) = auth.as_object_mut() {
            obj.insert("accessToken".to_string(), Value::String(new_token.clone()));
            obj.insert("tokenExpirationTimestamp".to_string(), json!(exp));
        }
        guard.put(None, "auth", auth);
        let _ = guard.save();
        Some(new_token)
    }

    async fn request_json(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        needs_auth: bool,
    ) -> Result<Value> {
        let url = format!("{}/{}", HYDRA_API_BASE, path.trim_start_matches('/'));
        let mut token = if needs_auth { self.access_token().await } else { None };

        for attempt in 0..2 {
            let mut req = self.client.request(method.clone(), &url);
            if let Some(ref t) = token {
                req = req.bearer_auth(t);
            }
            if let Some(ref b) = body {
                req = req.json(b);
            }
            let resp = req.send().await?;
            let status = resp.status().as_u16();
            if status == 401 && needs_auth && attempt == 0 {
                if let Some(fresh) = self.try_refresh().await {
                    token = Some(fresh);
                    continue;
                }
            }
            if status >= 200 && status < 300 {
                let text = resp.text().await.unwrap_or_default();
                let val = serde_json::from_str(&text).unwrap_or(Value::Null);
                return Ok(val);
            }
            return Err(anyhow!("HTTP {}", status));
        }
        Err(anyhow!("Unauthorized"))
    }

    pub async fn fetch_featured(&self) -> Vec<CatalogueGame> {
        self.request_json(Method::GET, "/catalogue/featured", None, false)
            .await
            .ok()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    pub async fn fetch_home_tab(&self, tab: &str) -> Vec<CatalogueGame> {
        let path = format!("/catalogue/{}?take=12&skip=0", tab);
        self.request_json(Method::GET, &path, None, false)
            .await
            .ok()
            .and_then(|v| serde_json::from_value(v).ok())
            .unwrap_or_default()
    }

    pub async fn search_catalogue(&self, query: &str, page: usize, per_page: usize) -> CataloguePage {
        let q = query.trim();
        let skip = page.saturating_sub(1) * per_page;
        let payload = if q.is_empty() {
            json!({ "take": per_page, "skip": skip })
        } else {
            json!({ "title": q, "take": per_page, "skip": skip })
        };
        let val = self
            .request_json(Method::POST, "/catalogue/search", Some(payload), false)
            .await
            .unwrap_or(Value::Null);
        let count = val.get("count").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
        let games: Vec<CatalogueGame> = val
            .get("edges")
            .cloned()
            .and_then(|e| serde_json::from_value(e).ok())
            .unwrap_or_default();
        CataloguePage { count, games }
    }

    pub async fn fetch_game_details(&self, shop: &str, object_id: &str) -> GameDetailData {
        let mut out = GameDetailData::default();
        let game_key = format!("{}:{}", shop, object_id);

        if let Some(asset) = self.store.read().await.get(Some("gameShopAssets"), &game_key) {
            out.hero_url = asset
                .get("libraryHeroImageUrl")
                .and_then(|v| v.as_str())
                .map(String::from);
        }

        if shop == "steam" {
            let url = format!(
                "https://store.steampowered.com/api/appdetails?appids={}&l=english",
                object_id
            );
            if let Ok(resp) = self.client.get(&url).send().await {
                if let Ok(body) = resp.json::<Value>().await {
                    if let Some(data) = body
                        .get(object_id)
                        .filter(|e| e.get("success").and_then(|v| v.as_bool()).unwrap_or(false))
                        .and_then(|e| e.get("data"))
                    {
                        if let Some(desc) = data.get("short_description").and_then(|v| v.as_str()) {
                            out.short_description = strip_html(desc);
                        }
                        if let Some(about) = data
                            .get("about_the_game")
                            .or_else(|| data.get("detailed_description"))
                            .and_then(|v| v.as_str())
                        {
                            let cleaned = strip_html(about);
                            out.about_text = cleaned.chars().take(1600).collect();
                        }
                        if let Some(devs) = data.get("developers").and_then(|v| v.as_array()) {
                            out.developers = devs
                                .iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect();
                        }
                        if let Some(pubs) = data.get("publishers").and_then(|v| v.as_array()) {
                            out.publishers = pubs
                                .iter()
                                .filter_map(|v| v.as_str().map(String::from))
                                .collect();
                        }
                        if let Some(rd) = data
                            .get("release_date")
                            .and_then(|v| v.get("date"))
                            .and_then(|v| v.as_str())
                        {
                            out.release_date = rd.to_string();
                        }
                        if let Some(genres) = data.get("genres").and_then(|v| v.as_array()) {
                            out.genres = genres
                                .iter()
                                .filter_map(|g| g.get("description").and_then(|v| v.as_str()).map(String::from))
                                .collect();
                        }
                        if let Some(shots) = data.get("screenshots").and_then(|v| v.as_array()) {
                            out.screenshots = shots
                                .iter()
                                .take(8)
                                .filter_map(|s| {
                                    let thumb = s.get("path_thumbnail").and_then(|v| v.as_str())?;
                                    let full = s
                                        .get("path_full")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or(thumb);
                                    Some(ScreenshotItem {
                                        thumb_url: thumb.to_string(),
                                        full_url: full.to_string(),
                                    })
                                })
                                .collect();
                        }
                    }
                }
            }
        }

        if out.hero_url.is_none() {
            if let Ok(a) = self
                .request_json(
                    Method::GET,
                    &format!("/games/{}/{}/assets", shop, object_id),
                    None,
                    false,
                )
                .await
            {
                out.hero_url = a
                    .get("libraryHeroImageUrl")
                    .and_then(|v| v.as_str())
                    .map(String::from)
                    .or_else(|| a.get("libraryImageUrl").and_then(|v| v.as_str()).map(String::from));
            }
        }

        out
    }

    pub async fn fetch_friends(&self) -> FriendsData {
        let (friends_res, reqs_res) = tokio::join!(
            self.request_json(
                Method::GET,
                "/profile/friends?shop=steam&shop=launchbox&take=30&skip=0",
                None,
                true,
            ),
            self.request_json(Method::GET, "/profile/friend-requests", None, true)
        );
        let friends_val = friends_res.unwrap_or(Value::Null);
        let reqs_val = reqs_res.unwrap_or(Value::Null);

        let mut friends = Vec::new();
        if let Some(arr) = friends_val.get("friends").and_then(|v| v.as_array()) {
            for f in arr {
                let id = f.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let display_name = f
                    .get("displayName")
                    .and_then(|v| v.as_str())
                    .unwrap_or("User")
                    .to_string();
                let profile_image_url = f
                    .get("profileImageUrl")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let is_online = f.get("isOnline").and_then(|v| v.as_bool()).unwrap_or(false);
                let current_game = f
                    .get("currentGame")
                    .and_then(|g| g.get("title"))
                    .and_then(|v| v.as_str())
                    .map(String::from);
                friends.push(FriendItem {
                    id,
                    display_name,
                    profile_image_url,
                    is_online,
                    current_game,
                });
            }
        }

        let mut requests = Vec::new();
        if let Some(arr) = reqs_val.as_array() {
            for r in arr {
                let id = r.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                if id.is_empty() {
                    continue;
                }
                requests.push(FriendRequestItem {
                    id,
                    display_name: r
                        .get("displayName")
                        .and_then(|v| v.as_str())
                        .unwrap_or("User")
                        .to_string(),
                    profile_image_url: r
                        .get("profileImageUrl")
                        .and_then(|v| v.as_str())
                        .map(String::from),
                    req_type: r
                        .get("type")
                        .and_then(|v| v.as_str())
                        .unwrap_or("RECEIVED")
                        .to_string(),
                });
            }
        }

        let online_count = friends_val
            .get("onlineFriends")
            .and_then(|v| v.as_u64())
            .map(|n| n as usize)
            .unwrap_or_else(|| friends.iter().filter(|f| f.is_online).count());
        let request_count = requests.iter().filter(|r| r.req_type == "RECEIVED").count();

        FriendsData {
            friends,
            requests,
            online_count,
            request_count,
        }
    }

    pub async fn send_friend_request(&self, friend_code: &str) -> Result<()> {
        self.request_json(
            Method::POST,
            "/profile/friend-requests",
            Some(json!({ "friendCode": friend_code.trim() })),
            true,
        )
        .await?;
        Ok(())
    }

    pub async fn respond_friend_request(&self, user_id: &str, accept: bool) -> Result<()> {
        let state = if accept { "ACCEPTED" } else { "REFUSED" };
        self.request_json(
            Method::PATCH,
            &format!("/profile/friend-requests/{}", user_id),
            Some(json!({ "requestState": state })),
            true,
        )
        .await?;
        Ok(())
    }

    pub async fn cancel_friend_request(&self, user_id: &str) -> Result<()> {
        self.request_json(
            Method::DELETE,
            &format!("/profile/friend-requests/{}", user_id),
            None,
            true,
        )
        .await?;
        Ok(())
    }

    pub async fn lookup_user(&self, code: &str) -> Option<FriendItem> {
        let q = code.trim();
        if q.is_empty() {
            return None;
        }
        let u = self
            .request_json(Method::GET, &format!("/users/{}", q), None, true)
            .await
            .ok()?;
        let id = u.get("id").and_then(|v| v.as_str())?.to_string();
        Some(FriendItem {
            id,
            display_name: u
                .get("displayName")
                .and_then(|v| v.as_str())
                .unwrap_or("User")
                .to_string(),
            profile_image_url: u.get("profileImageUrl").and_then(|v| v.as_str()).map(String::from),
            is_online: false,
            current_game: None,
        })
    }

    pub async fn fetch_profile(&self, user_id: &str) -> Result<ProfileData> {
        let user_path = format!("/users/{}", user_id);
        let stats_path = format!("/users/{}/stats", user_id);
        let (user_res, stats_res) = tokio::join!(
            self.request_json(Method::GET, &user_path, None, true),
            self.request_json(Method::GET, &stats_path, None, true)
        );
        let u = user_res?;
        let s = stats_res.unwrap_or(Value::Null);

        let mut top_genres: Vec<(String, u64)> = s
            .get("topGenres")
            .and_then(|v| v.as_object())
            .map(|m| {
                m.iter()
                    .filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n)))
                    .collect()
            })
            .unwrap_or_default();
        top_genres.sort_by(|a, b| b.1.cmp(&a.1));
        top_genres.truncate(6);

        let recent_games = u
            .get("recentGames")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .take(12)
                    .map(|g| ProfileGameItem {
                        shop: g.get("shop").and_then(|v| v.as_str()).unwrap_or("steam").to_string(),
                        object_id: g.get("objectId").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        title: g.get("title").and_then(|v| v.as_str()).unwrap_or("Game").to_string(),
                        cover_url: g
                            .get("libraryImageUrl")
                            .or_else(|| g.get("headerImageUrl"))
                            .or_else(|| g.get("coverImageUrl"))
                            .and_then(|v| v.as_str())
                            .map(String::from),
                        hero_url: g
                            .get("libraryHeroImageUrl")
                            .or_else(|| g.get("libraryImageUrl"))
                            .and_then(|v| v.as_str())
                            .map(String::from),
                        play_time_secs: g.get("playTimeInSeconds").and_then(|v| v.as_u64()).unwrap_or(0),
                    })
                    .collect()
            })
            .unwrap_or_default();

        let badges = u
            .get("badges")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|b| b.as_str().map(|x| x.replace('_', " ")))
                    .collect()
            })
            .unwrap_or_default();

        Ok(ProfileData {
            id: u.get("id").and_then(|v| v.as_str()).unwrap_or(user_id).to_string(),
            username: u.get("username").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            display_name: u.get("displayName").and_then(|v| v.as_str()).unwrap_or("User").to_string(),
            bio: u.get("bio").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            profile_image_url: u.get("profileImageUrl").and_then(|v| v.as_str()).map(String::from),
            background_image_url: u.get("backgroundImageUrl").and_then(|v| v.as_str()).map(String::from),
            badges,
            karma: u.get("karma").and_then(|v| v.as_i64()).unwrap_or(0),
            created_at: u
                .get("createdAt")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .chars()
                .take(10)
                .collect(),
            library_count: s.get("libraryCount").and_then(|v| v.as_u64()).unwrap_or(0),
            friends_count: s.get("friendsCount").and_then(|v| v.as_u64()).unwrap_or(0),
            total_playtime_secs: s
                .get("totalPlayTimeInSeconds")
                .and_then(|v| v.get("value").and_then(|x| x.as_u64()).or_else(|| v.as_u64()))
                .unwrap_or(0),
            top_genres,
            recent_games,
        })
    }

    pub async fn fetch_chats(&self) -> Vec<ChatConversation> {
        let val = self
            .request_json(Method::GET, "/profile/chats", None, true)
            .await
            .unwrap_or(Value::Null);
        val.get("conversations")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .map(|c| {
                        let friend = c.get("friend");
                        ChatConversation {
                            friend_id: c
                                .get("friendId")
                                .or_else(|| friend.and_then(|f| f.get("id")))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            display_name: friend
                                .and_then(|f| f.get("displayName"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("Friend")
                                .to_string(),
                            profile_image_url: friend
                                .and_then(|f| f.get("profileImageUrl"))
                                .and_then(|v| v.as_str())
                                .map(String::from),
                            last_message: c
                                .get("lastMessage")
                                .and_then(|m| m.get("body"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_string(),
                            unread_count: c.get("unreadCount").and_then(|v| v.as_u64()).unwrap_or(0),
                        }
                    })
                    .filter(|c| !c.friend_id.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub async fn fetch_chat_messages(&self, friend_id: &str) -> Vec<ChatMessageItem> {
        let val = self
            .request_json(
                Method::GET,
                &format!("/profile/chats/{}/messages?take=40", friend_id),
                None,
                true,
            )
            .await
            .unwrap_or(Value::Null);
        let mut msgs: Vec<ChatMessageItem> = val
            .get("messages")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|m| !m.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false))
                    .map(|m| ChatMessageItem {
                        seq: m.get("seq").and_then(|v| v.as_i64()).unwrap_or(0),
                        sender_id: m.get("senderId").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        body: m.get("body").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        created_at: m.get("createdAt").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        msgs.sort_by_key(|m| m.seq);
        msgs
    }

    pub async fn send_chat_message(&self, friend_id: &str, body: &str) -> Result<ChatMessageItem> {
        let nonce = uuid::Uuid::new_v4().to_string();
        let val = self
            .request_json(
                Method::POST,
                &format!("/profile/chats/{}/messages", friend_id),
                Some(json!({ "body": body, "clientNonce": nonce })),
                true,
            )
            .await?;
        let m = val.get("message").unwrap_or(&val);
        Ok(ChatMessageItem {
            seq: m.get("seq").and_then(|v| v.as_i64()).unwrap_or(0),
            sender_id: m.get("senderId").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            body: m.get("body").and_then(|v| v.as_str()).unwrap_or(body).to_string(),
            created_at: m
                .get("createdAt")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        })
    }

    pub async fn complete_auth_from_input(
        &self,
        raw: &str,
    ) -> Result<(Value, Value, Vec<Value>)> {
        let auth_val = decode_auth_input(raw)?;
        let access = auth_val
            .get("accessToken")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Missing accessToken"))?
            .to_string();

        let me_url = format!("{}/profile/me", HYDRA_API_BASE);
        let resp = self.client.get(&me_url).bearer_auth(&access).send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("Invalid or expired token (HTTP {})", resp.status()));
        }
        let me: Value = resp.json().await?;
        let uid = me
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Profile missing user id"))?;

        let mut user_obj = serde_json::Map::new();
        user_obj.insert("id".to_string(), Value::String(uid.to_string()));
        for k in [
            "displayName",
            "username",
            "profileImageUrl",
            "backgroundImageUrl",
            "bio",
            "email",
            "subscription",
        ] {
            if let Some(v) = me.get(k) {
                if !v.is_null() {
                    user_obj.insert(k.to_string(), v.clone());
                }
            }
        }
        let user_val = Value::Object(user_obj);

        let mut cloud_games = Vec::new();
        for extra in ["", "&shop=launchbox"] {
            let mut skip = 0usize;
            loop {
                let g_url = format!(
                    "{}/profile/games?take=100&skip={}{}",
                    HYDRA_API_BASE, skip, extra
                );
                let Ok(gres) = self.client.get(&g_url).bearer_auth(&access).send().await else {
                    break;
                };
                if !gres.status().is_success() {
                    break;
                }
                let Ok(arr) = gres.json::<Vec<Value>>().await else {
                    break;
                };
                let count = arr.len();
                cloud_games.extend(arr);
                if count < 100 {
                    break;
                }
                skip += 100;
                if skip >= 1000 {
                    break;
                }
            }
        }

        {
            let mut guard = self.store.write().await;
            guard.put(None, "auth", auth_val.clone());
            guard.put(None, "user", user_val.clone());
            let _ = guard.save();
        }

        Ok((auth_val, user_val, cloud_games))
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn decode_b64(input: &str) -> Option<Vec<u8>> {
    let clean: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '=')
        .map(|c| match c {
            '-' => '+',
            '_' => '/',
            _ => c,
        })
        .collect();
    if clean.is_empty() {
        return None;
    }
    let val = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some((c - b'A') as u32),
            b'a'..=b'z' => Some((c - b'a' + 26) as u32),
            b'0'..=b'9' => Some((c - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let bytes = clean.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0;
    while i < bytes.len() {
        let b0 = val(bytes[i])?;
        let b1 = val(*bytes.get(i + 1)?)?;
        let b2 = bytes.get(i + 2).and_then(|c| val(*c));
        let b3 = bytes.get(i + 3).and_then(|c| val(*c));
        let triple = (b0 << 18) | (b1 << 12) | (b2.unwrap_or(0) << 6) | b3.unwrap_or(0);
        out.push(((triple >> 16) & 0xff) as u8);
        if b2.is_some() {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if b3.is_some() {
            out.push((triple & 0xff) as u8);
        }
        i += 4;
    }
    Some(out)
}

fn decode_auth_input(raw: &str) -> Result<Value> {
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'').trim();
    if trimmed.is_empty() {
        return Err(anyhow!("Paste a Hydra login URL, payload, or token"));
    }

    let candidate_json = if let Some(pos) = trimmed.find("payload=") {
        let rest = &trimmed[pos + 8..];
        let end = rest.find(['&', '#']).unwrap_or(rest.len());
        let encoded = percent_decode(&rest[..end]);
        let bytes = decode_b64(&encoded).ok_or_else(|| anyhow!("Invalid base64 payload"))?;
        String::from_utf8(bytes).map_err(|_| anyhow!("Invalid UTF-8 in payload"))?
    } else if trimmed.starts_with('{') {
        trimmed.to_string()
    } else if let Some(bytes) = decode_b64(trimmed) {
        if let Ok(s) = String::from_utf8(bytes) {
            if s.trim_start().starts_with('{') {
                s
            } else {
                String::new()
            }
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    if !candidate_json.is_empty() {
        if let Ok(parsed) = serde_json::from_str::<Value>(&candidate_json) {
            if let Some(access) = parsed.get("accessToken").and_then(|v| v.as_str()) {
                let refresh = parsed
                    .get("refreshToken")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let expires_in = parsed
                    .get("expiresIn")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(3600);
                let exp = parsed
                    .get("tokenExpirationTimestamp")
                    .and_then(|v| v.as_i64())
                    .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() + expires_in * 1000);
                return Ok(json!({
                    "accessToken": access,
                    "refreshToken": refresh,
                    "tokenExpirationTimestamp": exp,
                }));
            }
        }
    }

    if trimmed.split('.').count() == 3 && !trimmed.contains(char::is_whitespace) {
        return Ok(json!({
            "accessToken": trimmed,
            "refreshToken": "",
            "tokenExpirationTimestamp": chrono::Utc::now().timestamp_millis() + 3600_000,
        }));
    }

    Err(anyhow!("Could not parse Hydra login link or token"))
}

fn strip_html(input: &str) -> String {
    let pre = input
        .replace("<br>", "\n")
        .replace("<br/>", "\n")
        .replace("<br />", "\n")
        .replace("</p>", "\n\n")
        .replace("</li>", "\n");
    let mut out = String::with_capacity(pre.len());
    let mut in_tag = false;
    for c in pre.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    let decoded = out
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ");
    let mut clean = String::with_capacity(decoded.len());
    let mut prev_nl = 0usize;
    for line in decoded.lines() {
        let t = line.trim();
        if t.is_empty() {
            if prev_nl == 0 && !clean.is_empty() {
                clean.push_str("\n\n");
                prev_nl = 1;
            }
        } else {
            if prev_nl == 0 && !clean.is_empty() {
                clean.push('\n');
            }
            clean.push_str(t);
            prev_nl = 0;
        }
    }
    clean.trim().to_string()
}
