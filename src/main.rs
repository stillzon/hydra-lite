#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

mod db;
mod downloads;
mod hydra_api;
mod img_cache;
mod launcher;
mod sources;
mod text_input;

use db::{data_dir, StoreData};
use downloads::{extract_archive, hoster_label, is_archive, DlEvent, DlStatus, DlTask, DownloadEngine};
use gpui::{
    div, image_cache, img, linear_color_stop, linear_gradient, point, prelude::*, px, rgb, rgba,
    size, App, Application, Bounds, ClipboardItem, Context, Entity, FontWeight, MouseButton,
    MouseDownEvent, ObjectFit, Render, RetainAllImageCache, ScrollDelta, ScrollHandle,
    ScrollWheelEvent, SharedString, Window, WindowBounds, WindowOptions,
};
use hydra_api::{
    CatalogueGame, CataloguePage, ChatConversation, ChatMessageItem, FriendItem, FriendsData,
    GameDetailData, HydraApiClient, ProfileData,
};
use img_cache::ImageFetcher;
use launcher::ProtonVersion;
use serde_json::{json, Value};
use sources::SourceRelease;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use text_input::{TextField, TextFieldEvent};
use tokio::sync::{mpsc, RwLock};

static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

#[cfg(target_os = "linux")]
extern "C" {
    fn malloc_trim(pad: usize) -> i32;
}

fn trim_heap() {
    #[cfg(target_os = "linux")]
    unsafe {
        malloc_trim(0);
    }
}

fn runtime() -> &'static tokio::runtime::Runtime {
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(4)
            .enable_all()
            .build()
            .expect("tokio")
    })
}

const LOGO_YELLOW_PNG: &[u8] = include_bytes!("../assets/hydra-logo-yellow.png");
const CHAT_ICON_PNG: &[u8] = include_bytes!("../assets/chat-icon.png");
const CHAT_ICON_DARK_PNG: &[u8] = include_bytes!("../assets/chat-icon-dark.png");

fn ensure_bundled_asset(name: &str, bytes: &[u8]) -> PathBuf {
    let p = data_dir().join(name);
    if !p.exists() {
        let _ = std::fs::write(&p, bytes);
    }
    p
}

fn try_forward_auth_uri(uri: &str) -> bool {
    let port_file = data_dir().join("auth_ipc.port");
    let Ok(raw) = std::fs::read_to_string(port_file) else {
        return false;
    };
    let Ok(port) = raw.trim().parse::<u16>() else {
        return false;
    };
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    if let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(250)) {
        use std::io::Write;
        let _ = stream.write_all(format!("{}\n", uri.trim()).as_bytes());
        let _ = stream.flush();
        return true;
    }
    false
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--migrate") {
        match StoreData::migrate_from_hydra() {
            Ok(store) => {
                let games = store.build_library("visible").len();
                let srcs = store.values(Some("downloadSources")).len();
                println!("Migrated {} games, {} sources from Hydra DB", games, srcs);
                return;
            }
            Err(e) => {
                eprintln!("Migration failed: {:#}", e);
                std::process::exit(1);
            }
        }
    }

    let cli_auth_uri = args
        .iter()
        .find(|a| a.starts_with("hydralauncher://") || a.starts_with("hydra-lite://"))
        .cloned();
    if let Some(ref uri) = cli_auth_uri {
        if try_forward_auth_uri(uri) {
            return;
        }
        let _ = std::fs::write(data_dir().join("pending_auth_uri.txt"), uri.trim());
    }

    let store = StoreData::load_or_fresh();
    let (w, h) = store.screen_size();

    Application::new().run(move |cx: &mut App| {
        let bounds = Bounds::centered(None, size(px(w as f32), px(h as f32)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                ..Default::default()
            },
            |_, cx| cx.new(|cx| HydraApp::new(store, cx)),
        )
        .unwrap();
        cx.activate(true);
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Page {
    Home,
    Catalogue,
    Library,
    GameDetails(String, String, String),
    Downloads,
    Friends,
    Chat(Option<String>),
    Profile(String),
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HomeTab {
    Hot,
    Weekly,
    Achievements,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CatalogueMode {
    HydraApi,
    LocalSources,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LibraryFilter {
    All,
    Favorites,
    Installed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    General,
    Sources,
}

const CATALOGUE_PER_PAGE: usize = 24;
const SOURCES_PER_PAGE: usize = 30;

enum BgEvent {
    ImageReady(String, PathBuf),
    FeaturedLoaded(Vec<CatalogueGame>),
    HomeTabLoaded(HomeTab, Vec<CatalogueGame>),
    CatalogueLoaded(usize, CataloguePage),
    SourcesSynced(Vec<SourceRelease>, usize),
    GameDetailsLoaded(String, GameDetailData),
    FriendsLoaded(FriendsData),
    FriendLookupLoaded(Option<FriendItem>),
    FriendActionDone(Result<String, String>),
    ProfileLoaded(String, Result<ProfileData, String>),
    ChatsLoaded(Vec<ChatConversation>),
    ChatMessagesLoaded(String, Vec<ChatMessageItem>),
    ChatSent(String, Result<ChatMessageItem, String>),
    FolderPicked(Option<String>),
    Dl(DlEvent),
    Extracted(u64, Result<String, String>),
    Remigrated(Result<StoreData, String>),
    AuthUriReceived(String),
    AuthCompleted(Result<(Value, Value, Vec<Value>), String>),
}

#[derive(Debug, Clone)]
struct PendingDownload {
    game_key: Option<String>,
    title: String,
    source_name: String,
    file_size: String,
    cover_url: Option<String>,
    uris: Vec<String>,
    selected_uri: usize,
    selected_proton: String,
}

#[derive(Debug, Clone)]
enum ContextMenu {
    LibraryGame {
        x: f32,
        y: f32,
        game_key: String,
        shop: String,
        oid: String,
        title: String,
        hero: Option<String>,
        is_fav: bool,
        exe_path: Option<String>,
    },
    DownloadItem {
        x: f32,
        y: f32,
        dl_id: u64,
    },
}

#[derive(Debug, Clone)]
struct DeleteFilesConfirm {
    game_key: String,
    title: String,
    folder_path: String,
}

struct HydraApp {
    store_arc: Arc<RwLock<StoreData>>,
    store: StoreData,
    api: HydraApiClient,
    img_fetcher: ImageFetcher,
    img_paths: HashMap<String, PathBuf>,
    page_img_cache: Entity<RetainAllImageCache>,
    clear_img_cache: bool,
    logo_path: PathBuf,
    chat_icon_light: PathBuf,
    chat_icon_dark: PathBuf,
    img_tx: mpsc::UnboundedSender<(String, PathBuf)>,
    bg_tx: mpsc::UnboundedSender<BgEvent>,

    page: Page,
    history: Vec<Page>,
    toast: Option<String>,
    toast_ticks: u8,

    global_search: Entity<TextField>,
    catalogue_search: Entity<TextField>,
    library_search: Entity<TextField>,
    edit_exe: Entity<TextField>,
    edit_wine: Entity<TextField>,
    edit_opts: Entity<TextField>,
    pref_dl_path: Entity<TextField>,
    pref_proton: Entity<TextField>,
    pref_wine: Entity<TextField>,
    pref_net: Entity<TextField>,
    new_src_name: Entity<TextField>,
    new_src_url: Entity<TextField>,
    chat_input: Entity<TextField>,
    dl_folder_input: Entity<TextField>,
    dl_modal: Option<PendingDownload>,
    protons: Vec<ProtonVersion>,

    featured: Vec<CatalogueGame>,
    featured_idx: usize,
    home_tab: HomeTab,
    home_games: Vec<CatalogueGame>,
    loading_home: bool,

    catalogue_mode: CatalogueMode,
    catalogue_results: Vec<CatalogueGame>,
    catalogue_page: usize,
    catalogue_total: usize,
    loading_catalogue: bool,
    releases: Vec<SourceRelease>,
    releases_loaded: bool,
    sources_page: usize,
    syncing_sources: bool,
    page_jump: Entity<TextField>,

    main_scroll: ScrollHandle,
    scroll_cur_y: f32,
    scroll_target_y: f32,
    scroll_animating: bool,
    chat_scroll: ScrollHandle,
    chat_scroll_cur_y: f32,
    chat_scroll_target_y: f32,
    chat_scroll_animating: bool,

    library_filter: LibraryFilter,
    library_cache: Vec<Value>,

    detail_key: String,
    detail_info: Option<GameDetailData>,
    detail_loading: bool,
    selected_shot: usize,
    show_dl_options: bool,
    about_expanded: bool,

    dl_engine: DownloadEngine,
    downloads: Vec<DlTask>,
    next_dl_id: u64,

    friends: FriendsData,
    loading_friends: bool,
    show_add_friend: bool,
    friend_code_input: Entity<TextField>,
    friend_lookup: Option<FriendItem>,
    friend_lookup_busy: bool,

    context_menu: Option<ContextMenu>,
    delete_confirm: Option<DeleteFilesConfirm>,

    profile_target: String,
    profile_data: Option<ProfileData>,
    profile_loading: bool,

    chats: Vec<ChatConversation>,
    chat_messages: Vec<ChatMessageItem>,
    chat_loading: bool,
    chat_sending: bool,

    settings_tab: SettingsTab,

    show_auth_modal: bool,
    auth_input: Entity<TextField>,
    auth_busy: bool,
    auth_status: Option<String>,
}

impl HydraApp {
    fn new(store: StoreData, cx: &mut Context<Self>) -> Self {
        let store_arc = Arc::new(RwLock::new(store.clone()));
        let api = HydraApiClient::new(store_arc.clone());
        let img_fetcher = ImageFetcher::new_fast();
        let (bg_tx, mut bg_rx) = mpsc::unbounded_channel::<BgEvent>();
        let (img_tx, mut img_rx) = mpsc::unbounded_channel::<(String, PathBuf)>();

        let bg_tx_img = bg_tx.clone();
        runtime().spawn(async move {
            while let Some((k, p)) = img_rx.recv().await {
                let _ = bg_tx_img.send(BgEvent::ImageReady(k, p));
            }
        });

        let prefs = store.get_preferences();
        let dl_path_init = store.get_downloads_path();
        let proton_init = prefs
            .get("defaultProtonPath")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let wine_init = prefs
            .get("defaultWinePrefixPath")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let net_init = prefs
            .get("torrentNetworkInterface")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();

        let global_search = cx.new(|cx| TextField::new(cx, "Search games...", ""));
        let catalogue_search = cx.new(|cx| TextField::new(cx, "Search catalogue or sources...", ""));
        let library_search = cx.new(|cx| TextField::new(cx, "Filter library...", ""));
        let edit_exe = cx.new(|cx| TextField::new(cx, "Path to game executable...", ""));
        let edit_wine = cx.new(|cx| TextField::new(cx, "Default Wine prefix if empty", ""));
        let edit_opts = cx.new(|cx| TextField::new(cx, "-dx11 -novid", ""));
        let pref_dl_path = cx.new(|cx| TextField::new(cx, "Downloads directory...", dl_path_init.clone()));
        let pref_proton = cx.new(|cx| TextField::new(cx, "Default Proton path (Linux)...", proton_init.clone()));
        let pref_wine = cx.new(|cx| TextField::new(cx, "Default Wine prefix path (Linux)...", wine_init));
        let pref_net = cx.new(|cx| TextField::new(cx, "Optional network interface", net_init));
        let new_src_name = cx.new(|cx| TextField::new(cx, "Source Name", ""));
        let new_src_url = cx.new(|cx| TextField::new(cx, "https://example.com/source.json", ""));
        let chat_input = cx.new(|cx| TextField::new(cx, "Write a message...", ""));
        let dl_folder_input = cx.new(|cx| TextField::new(cx, "Choose download folder...", dl_path_init.clone()));
        let page_jump = cx.new(|cx| TextField::new(cx, "Page #", ""));
        let friend_code_input = cx.new(|cx| TextField::new(cx, "Enter friend code or search name...", ""));
        let auth_input = cx.new(|cx| TextField::new(cx, "Paste hydralauncher://auth?payload=... link or token...", ""));
        let protons = launcher::discover_protons(&proton_init);

        cx.subscribe(&global_search, |this, _, ev: &TextFieldEvent, cx| {
            if let TextFieldEvent::Submit(q) = ev {
                let q = q.trim().to_string();
                if !q.is_empty() {
                    this.catalogue_search.update(cx, |f, cx| f.set_value(q.clone(), cx));
                    this.catalogue_mode = CatalogueMode::HydraApi;
                    this.navigate(Page::Catalogue, cx);
                    this.run_catalogue_page(q, 1, cx);
                }
            }
        })
        .detach();

        cx.subscribe(&catalogue_search, |this, _, ev: &TextFieldEvent, cx| match ev {
            TextFieldEvent::Submit(q) => {
                if this.catalogue_mode == CatalogueMode::HydraApi {
                    this.run_catalogue_page(q.clone(), 1, cx);
                } else {
                    this.sources_page = 1;
                    this.reset_main_scroll();
                    cx.notify();
                }
            }
            TextFieldEvent::Changed => {
                if this.catalogue_mode == CatalogueMode::LocalSources {
                    this.sources_page = 1;
                    cx.notify();
                }
            }
        })
        .detach();

        cx.subscribe(&page_jump, |this, _, ev: &TextFieldEvent, cx| {
            if let TextFieldEvent::Submit(raw) = ev {
                if let Ok(p) = raw.trim().parse::<usize>() {
                    if p >= 1 {
                        this.page_jump.update(cx, |f, cx| f.set_value(String::new(), cx));
                        match this.catalogue_mode {
                            CatalogueMode::HydraApi => {
                                let max_p = this.catalogue_total.div_ceil(CATALOGUE_PER_PAGE).max(1);
                                let q = this.catalogue_search.read(cx).value.clone();
                                this.run_catalogue_page(q, p.min(max_p), cx);
                            }
                            CatalogueMode::LocalSources => {
                                this.ensure_releases_loaded();
                                let q = this.catalogue_search.read(cx).value.clone();
                                let total = sources::search_all(&this.releases, &q).len();
                                let max_p = total.div_ceil(SOURCES_PER_PAGE).max(1);
                                this.sources_page = p.min(max_p);
                                this.reset_main_scroll();
                                cx.notify();
                            }
                        }
                    }
                }
            }
        })
        .detach();

        cx.subscribe(&library_search, |_, _, ev: &TextFieldEvent, cx| {
            if matches!(ev, TextFieldEvent::Changed) {
                cx.notify();
            }
        })
        .detach();

        cx.subscribe(&chat_input, |this, _, ev: &TextFieldEvent, cx| {
            if let TextFieldEvent::Submit(_) = ev {
                this.send_active_chat(cx);
            }
        })
        .detach();

        cx.subscribe(&friend_code_input, |this, _, ev: &TextFieldEvent, cx| match ev {
            TextFieldEvent::Submit(code) => {
                this.lookup_or_add_friend(code.clone(), cx);
            }
            TextFieldEvent::Changed => {
                this.friend_lookup = None;
                cx.notify();
            }
        })
        .detach();

        let page_img_cache = RetainAllImageCache::new(cx);
        let library_cache = store.build_library("visible");

        let mut app = Self {
            store_arc,
            store,
            api: api.clone(),
            img_fetcher,
            img_paths: HashMap::new(),
            page_img_cache,
            clear_img_cache: false,
            logo_path: ensure_bundled_asset("hydra-logo-yellow.png", LOGO_YELLOW_PNG),
            chat_icon_light: ensure_bundled_asset("chat-icon.png", CHAT_ICON_PNG),
            chat_icon_dark: ensure_bundled_asset("chat-icon-dark.png", CHAT_ICON_DARK_PNG),
            img_tx,
            bg_tx: bg_tx.clone(),
            page: Page::Home,
            history: Vec::new(),
            toast: None,
            toast_ticks: 0,
            global_search,
            catalogue_search,
            library_search,
            edit_exe,
            edit_wine,
            edit_opts,
            pref_dl_path,
            pref_proton,
            pref_wine,
            pref_net,
            new_src_name,
            new_src_url,
            chat_input,
            dl_folder_input,
            dl_modal: None,
            protons,
            featured: Vec::new(),
            featured_idx: 0,
            home_tab: HomeTab::Hot,
            home_games: Vec::new(),
            loading_home: true,
            catalogue_mode: CatalogueMode::HydraApi,
            catalogue_results: Vec::new(),
            catalogue_page: 1,
            catalogue_total: 0,
            loading_catalogue: false,
            releases: Vec::new(),
            releases_loaded: false,
            sources_page: 1,
            syncing_sources: false,
            page_jump,
            main_scroll: ScrollHandle::new(),
            scroll_cur_y: 0.0,
            scroll_target_y: 0.0,
            scroll_animating: false,
            chat_scroll: ScrollHandle::new(),
            chat_scroll_cur_y: 0.0,
            chat_scroll_target_y: 0.0,
            chat_scroll_animating: false,
            library_filter: LibraryFilter::All,
            library_cache,
            detail_key: String::new(),
            detail_info: None,
            detail_loading: false,
            selected_shot: 0,
            show_dl_options: false,
            about_expanded: true,
            dl_engine: DownloadEngine::new(),
            downloads: Vec::new(),
            next_dl_id: 1,
            friends: FriendsData::default(),
            loading_friends: false,
            show_add_friend: false,
            friend_code_input,
            friend_lookup: None,
            friend_lookup_busy: false,
            context_menu: None,
            delete_confirm: None,
            profile_target: String::new(),
            profile_data: None,
            profile_loading: false,
            chats: Vec::new(),
            chat_messages: Vec::new(),
            chat_loading: false,
            chat_sending: false,
            settings_tab: SettingsTab::General,
            show_auth_modal: false,
            auth_input,
            auth_busy: false,
            auth_status: None,
        };

        let auth_in_ent = app.auth_input.clone();
        cx.subscribe(&auth_in_ent, |this, _, ev: &TextFieldEvent, cx| {
            if let TextFieldEvent::Submit(raw) = ev {
                this.submit_auth_token(raw.clone(), cx);
            }
        })
        .detach();

        let tx_ipc = bg_tx.clone();
        std::thread::spawn(move || {
            use std::io::BufRead;
            if let Ok(listener) = std::net::TcpListener::bind("127.0.0.1:0") {
                if let Ok(addr) = listener.local_addr() {
                    let _ = std::fs::write(data_dir().join("auth_ipc.port"), addr.port().to_string());
                }
                for stream in listener.incoming().flatten() {
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    if reader.read_line(&mut line).is_ok() {
                        let trimmed = line.trim().to_string();
                        if !trimmed.is_empty() {
                            let _ = tx_ipc.send(BgEvent::AuthUriReceived(trimmed));
                        }
                    }
                }
            }
        });

        let pending_file = data_dir().join("pending_auth_uri.txt");
        if let Ok(pending_uri) = std::fs::read_to_string(&pending_file) {
            let _ = std::fs::remove_file(&pending_file);
            let u = pending_uri.trim().to_string();
            if !u.is_empty() {
                app.submit_auth_token(u, cx);
            }
        }

        if let Some(url) = app
            .store
            .get(None, "user")
            .and_then(|u| u.get("profileImageUrl").and_then(|v| v.as_str()).map(String::from))
        {
            app.request_image("avatar".to_string(), url);
        }

        let tx1 = bg_tx.clone();
        let api1 = api.clone();
        runtime().spawn(async move {
            let list = api1.fetch_featured().await;
            let _ = tx1.send(BgEvent::FeaturedLoaded(list));
        });

        let tx2 = bg_tx.clone();
        let api2 = api.clone();
        runtime().spawn(async move {
            let list = api2.fetch_home_tab("hot").await;
            let _ = tx2.send(BgEvent::HomeTabLoaded(HomeTab::Hot, list));
        });

        let tx3 = bg_tx.clone();
        let api3 = api.clone();
        runtime().spawn(async move {
            let (data, chats) = tokio::join!(api3.fetch_friends(), api3.fetch_chats());
            let _ = tx3.send(BgEvent::FriendsLoaded(data));
            let _ = tx3.send(BgEvent::ChatsLoaded(chats));
        });

        cx.spawn(async move |this, cx| {
            let mut ticks: u64 = 0;
            loop {
                cx.background_executor().timer(Duration::from_millis(80)).await;
                ticks += 1;
                let mut batch = Vec::new();
                while let Ok(ev) = bg_rx.try_recv() {
                    batch.push(ev);
                }
                let do_trim = ticks % 150 == 0;
                let poll_chat = ticks % 55 == 0;
                let tick_toast = ticks % 12 == 0;
                if batch.is_empty() && !do_trim && !poll_chat && !tick_toast {
                    continue;
                }
                let ok = this.update(cx, |app, cx| {
                    if do_trim {
                        trim_heap();
                    }
                    let mut changed = false;
                    if tick_toast && app.toast.is_some() {
                        app.toast_ticks = app.toast_ticks.saturating_add(1);
                        if app.toast_ticks >= 4 {
                            app.toast = None;
                            app.toast_ticks = 0;
                            changed = true;
                        }
                    }
                    if poll_chat {
                        if let Page::Chat(Some(fid)) = &app.page {
                            let fid = fid.clone();
                            let api = app.api.clone();
                            let tx = app.bg_tx.clone();
                            runtime().spawn(async move {
                                let msgs = api.fetch_chat_messages(&fid).await;
                                let _ = tx.send(BgEvent::ChatMessagesLoaded(fid, msgs));
                            });
                        }
                    }
                    for ev in batch {
                        app.handle_bg(ev, cx);
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                });
                if ok.is_err() {
                    break;
                }
            }
        })
        .detach();

        app
    }

    fn my_user_id(&self) -> String {
        self.store
            .get(None, "user")
            .and_then(|u| u.get("id").and_then(|v| v.as_str()).map(String::from))
            .unwrap_or_default()
    }

    fn request_image(&mut self, key: String, url: String) {
        self.request_image_fb(key, url, None);
    }

    fn request_image_fb(&mut self, key: String, url: String, fallback: Option<String>) {
        if self.img_paths.contains_key(&key) {
            return;
        }
        if let Some(p) = self
            .img_fetcher
            .ensure(runtime(), key.clone(), url, fallback, self.img_tx.clone())
        {
            self.img_paths.insert(key, p);
        }
    }

    fn prune_for_page(&mut self, target: &Page) {
        self.img_paths.retain(|k, _| {
            if k == "avatar" || k.starts_with("friend:") || k.starts_with("dlcover:") {
                return true;
            }
            match target {
                Page::Home => k.starts_with("card:") || k.starts_with("hero:"),
                Page::Catalogue => k.starts_with("card:"),
                Page::Library => k.starts_with("cover:"),
                Page::GameDetails(..) => {
                    k.starts_with("hero:") || k.starts_with("shot:") || k.starts_with("shotfull:")
                }
                Page::Profile(..) => {
                    k.starts_with("pavatar:") || k.starts_with("banner:") || k.starts_with("pgame:")
                }
                _ => false,
            }
        });
        self.clear_img_cache = true;
        trim_heap();
    }

    fn ensure_page_images(&mut self) {
        match &self.page {
            Page::Home => {
                if let Some(hero) = self.featured.get(self.featured_idx).or_else(|| self.featured.first()).cloned() {
                    if let Some(u) = hero.hero_url() {
                        self.request_image_fb(format!("hero:{}", hero.key()), u, hero.steam_fallback_url());
                    }
                }
                let items: Vec<(String, String, Option<String>)> = self
                    .home_games
                    .iter()
                    .take(12)
                    .filter_map(|g| Some((format!("card:{}", g.key()), g.card_url()?, g.steam_fallback_url())))
                    .collect();
                for (k, u, fb) in items {
                    self.request_image_fb(k, u, fb);
                }
            }
            Page::Catalogue => {
                let items: Vec<(String, String, Option<String>)> = self
                    .catalogue_results
                    .iter()
                    .take(CATALOGUE_PER_PAGE)
                    .filter_map(|g| Some((format!("card:{}", g.key()), g.card_url()?, g.steam_fallback_url())))
                    .collect();
                for (k, u, fb) in items {
                    self.request_image_fb(k, u, fb);
                }
            }
            Page::Library => {
                let urls: Vec<(String, String, Option<String>)> = self
                    .library_cache
                    .iter()
                    .filter_map(|g| {
                        let id = g.get("id")?.as_str()?;
                        let shop = g.get("shop").and_then(|v| v.as_str()).unwrap_or("");
                        let oid = g.get("objectId").and_then(|v| v.as_str()).unwrap_or("");
                        let fb = if shop == "steam" && !oid.is_empty() {
                            Some(format!("https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/{}/header.jpg", oid))
                        } else {
                            None
                        };
                        let u = g
                            .get("coverImageUrl")
                            .or_else(|| g.get("libraryImageUrl"))
                            .and_then(|v| v.as_str())
                            .map(String::from)
                            .or_else(|| fb.clone())?;
                        Some((format!("cover:{}", id), u, fb))
                    })
                    .collect();
                for (k, u, fb) in urls {
                    self.request_image_fb(k, u, fb);
                }
            }
            _ => {}
        }
    }

    fn handle_bg(&mut self, ev: BgEvent, cx: &mut Context<Self>) {
        match ev {
            BgEvent::ImageReady(k, p) => {
                self.img_paths.insert(k, p);
            }
            BgEvent::FeaturedLoaded(list) => {
                if self.page == Page::Home {
                    if let Some(first) = list.first() {
                        if let Some(u) = first.hero_url() {
                            self.request_image(format!("hero:{}", first.key()), u);
                        }
                    }
                }
                self.featured = list;
            }
            BgEvent::HomeTabLoaded(tab, list) => {
                if tab != self.home_tab {
                    return;
                }
                self.loading_home = false;
                if self.page == Page::Home {
                    for g in list.iter().take(12) {
                        if let Some(u) = g.card_url() {
                            self.request_image_fb(format!("card:{}", g.key()), u, g.steam_fallback_url());
                        }
                    }
                }
                self.home_games = list;
            }
            BgEvent::CatalogueLoaded(req_page, cp) => {
                if req_page != self.catalogue_page {
                    return;
                }
                self.loading_catalogue = false;
                self.catalogue_total = cp.count;
                if self.page == Page::Catalogue {
                    for g in cp.games.iter().take(CATALOGUE_PER_PAGE) {
                        if let Some(u) = g.card_url() {
                            self.request_image_fb(format!("card:{}", g.key()), u, g.steam_fallback_url());
                        }
                    }
                }
                self.catalogue_results = cp.games;
            }
            BgEvent::SourcesSynced(list, ok) => {
                self.syncing_sources = false;
                self.releases_loaded = true;
                self.sources_page = 1;
                let total = list.len();
                self.releases = list;
                self.toast = Some(format!("Synced {} working releases from {} sources", total, ok));
                self.toast_ticks = 0;
            }
            BgEvent::GameDetailsLoaded(key, info) => {
                if key != self.detail_key {
                    return;
                }
                self.detail_loading = false;
                if let Some(ref u) = info.hero_url {
                    self.request_image(format!("hero:{}", key), u.clone());
                }
                for (i, s) in info.screenshots.iter().enumerate() {
                    self.request_image(format!("shot:{}:{}", key, i), s.thumb_url.clone());
                }
                if let Some(first) = info.screenshots.first() {
                    self.request_image(format!("shotfull:{}:0", key), first.full_url.clone());
                }
                self.detail_info = Some(info);
            }
            BgEvent::FriendsLoaded(data) => {
                self.loading_friends = false;
                for f in data.friends.iter().take(24) {
                    if let Some(ref u) = f.profile_image_url {
                        self.request_image(format!("friend:{}", f.id), u.clone());
                    }
                }
                for r in data.requests.iter().take(20) {
                    if let Some(ref u) = r.profile_image_url {
                        self.request_image(format!("friend:{}", r.id), u.clone());
                    }
                }
                self.friends = data;
            }
            BgEvent::FriendLookupLoaded(found) => {
                self.friend_lookup_busy = false;
                if let Some(ref u) = found {
                    if let Some(ref img_u) = u.profile_image_url {
                        self.request_image(format!("friend:{}", u.id), img_u.clone());
                    }
                } else {
                    self.toast = Some("User not found — check the 8-character Friend Code".into());
                    self.toast_ticks = 0;
                }
                self.friend_lookup = found;
            }
            BgEvent::FriendActionDone(res) => match res {
                Ok(msg) => {
                    self.toast = Some(msg);
                    self.toast_ticks = 0;
                    self.friend_lookup = None;
                    self.refresh_friends(cx);
                }
                Err(e) => {
                    self.toast = Some(format!("Friend error: {}", e));
                    self.toast_ticks = 0;
                }
            },
            BgEvent::ProfileLoaded(uid, res) => {
                if uid != self.profile_target {
                    return;
                }
                self.profile_loading = false;
                match res {
                    Ok(p) => {
                        if let Some(ref u) = p.profile_image_url {
                            self.request_image(format!("pavatar:{}", p.id), u.clone());
                        }
                        if let Some(ref u) = p.background_image_url {
                            self.request_image(format!("banner:{}", p.id), u.clone());
                        }
                        for g in p.recent_games.iter().take(12) {
                            if let Some(ref u) = g.cover_url {
                                self.request_image(format!("pgame:{}:{}", g.shop, g.object_id), u.clone());
                            }
                        }
                        self.profile_data = Some(p);
                    }
                    Err(e) => {
                        self.toast = Some(format!("Profile error: {}", e));
                    }
                }
            }
            BgEvent::ChatsLoaded(list) => {
                for c in &list {
                    if let Some(ref u) = c.profile_image_url {
                        self.request_image(format!("friend:{}", c.friend_id), u.clone());
                    }
                }
                self.chats = list;
                if let Page::Chat(None) = &self.page {
                    let first_id = self
                        .chats
                        .first()
                        .map(|c| c.friend_id.clone())
                        .or_else(|| self.friends.friends.first().map(|f| f.id.clone()));
                    if let Some(fid) = first_id {
                        self.select_chat_friend(fid, cx);
                    }
                }
            }
            BgEvent::ChatMessagesLoaded(fid, msgs) => {
                if let Page::Chat(Some(ref active)) = self.page {
                    if active == &fid {
                        self.chat_loading = false;
                        self.chat_messages = msgs;
                    }
                }
            }
            BgEvent::ChatSent(fid, res) => {
                self.chat_sending = false;
                match res {
                    Ok(msg) => {
                        if let Page::Chat(Some(ref active)) = self.page {
                            if active == &fid {
                                if !self.chat_messages.iter().any(|m| m.seq == msg.seq && msg.seq > 0) {
                                    self.chat_messages.push(msg.clone());
                                }
                            }
                        }
                        let api = self.api.clone();
                        let tx = self.bg_tx.clone();
                        runtime().spawn(async move {
                            let (chats, msgs) = tokio::join!(api.fetch_chats(), api.fetch_chat_messages(&fid));
                            let _ = tx.send(BgEvent::ChatsLoaded(chats));
                            let _ = tx.send(BgEvent::ChatMessagesLoaded(fid, msgs));
                        });
                    }
                    Err(e) => {
                        self.toast = Some(format!("Send failed: {}", e));
                    }
                }
            }
            BgEvent::FolderPicked(Some(path)) => {
                self.dl_folder_input.update(cx, |f, cx| f.set_value(path, cx));
            }
            BgEvent::FolderPicked(None) => {}
            BgEvent::Dl(ev) => match ev {
                DlEvent::Attached { id, torrent_id } => {
                    if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                        d.torrent_id = Some(torrent_id);
                    }
                }
                DlEvent::FilePath { id, path } => {
                    if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                        d.save_path = path;
                    }
                }
                DlEvent::Paused { id } => {
                    if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                        d.status = DlStatus::Paused;
                        d.speed_bps = 0.0;
                    }
                }
                DlEvent::Progress {
                    id,
                    downloaded,
                    total,
                    speed_bps,
                    peers,
                } => {
                    if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                        d.downloaded = downloaded;
                        d.total = total;
                        if d.status == DlStatus::Downloading {
                            d.speed_bps = speed_bps;
                        }
                        d.peers = peers;
                    }
                }
                DlEvent::Finished { id, save_path } => {
                    if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                        d.status = DlStatus::Completed;
                        d.save_path = save_path;
                        d.speed_bps = 0.0;
                        self.toast = Some(format!("Completed: {}", d.title));
                        self.toast_ticks = 0;
                    }
                }
                DlEvent::Failed { id, error } => {
                    if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                        d.status = DlStatus::Failed(error);
                        d.speed_bps = 0.0;
                    }
                }
            },
            BgEvent::Extracted(id, res) => {
                if let Some(d) = self.downloads.iter_mut().find(|d| d.id == id) {
                    match res {
                        Ok(out) => {
                            d.status = DlStatus::Extracted(out.clone());
                            self.toast = Some(format!("Extracted to {}", out));
                        }
                        Err(e) => {
                            d.status = DlStatus::Failed(e.clone());
                            self.toast = Some(format!("Extract error: {}", e));
                        }
                    }
                }
            }
            BgEvent::Remigrated(res) => match res {
                Ok(st) => {
                    let prefs = st.get_preferences();
                    let dl = prefs.get("downloadsPath").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let pr = prefs.get("defaultProtonPath").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let wp = prefs.get("defaultWinePrefixPath").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let ni = prefs.get("torrentNetworkInterface").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    self.pref_dl_path.update(cx, |f, cx| f.set_value(dl, cx));
                    self.pref_proton.update(cx, |f, cx| f.set_value(pr, cx));
                    self.pref_wine.update(cx, |f, cx| f.set_value(wp, cx));
                    self.pref_net.update(cx, |f, cx| f.set_value(ni, cx));
                    self.store = st;
                    self.persist_store();
                    self.toast = Some(format!("Synced {} games from Hydra DB", self.library_cache.len()));
                }
                Err(e) => self.toast = Some(format!("Sync failed: {}", e)),
            },
            BgEvent::AuthUriReceived(uri) => {
                self.submit_auth_token(uri, cx);
            }
            BgEvent::AuthCompleted(res) => {
                self.auth_busy = false;
                match res {
                    Ok((auth_val, user_val, cloud_games)) => {
                        self.store.put(None, "auth", auth_val);
                        self.store.put(None, "user", user_val.clone());

                        let mut added = 0usize;
                        for g in cloud_games {
                            if g.get("isDeleted").and_then(|v| v.as_bool()).unwrap_or(false) {
                                continue;
                            }
                            let shop = g.get("shop").and_then(|v| v.as_str()).unwrap_or("steam");
                            let oid = g.get("objectId").and_then(|v| v.as_str()).unwrap_or("");
                            if oid.is_empty() {
                                continue;
                            }
                            let key = format!("{}:{}", shop, oid);
                            if self.store.get(Some("games"), &key).is_none() {
                                self.store.put(Some("games"), &key, g);
                                added += 1;
                            }
                        }

                        self.persist_store();
                        if let Some(url) = user_val
                            .get("profileImageUrl")
                            .and_then(|v| v.as_str())
                            .map(String::from)
                        {
                            self.img_paths.remove("avatar");
                            self.request_image("avatar".to_string(), url);
                        }
                        self.show_auth_modal = false;
                        self.auth_status = None;
                        self.auth_input.update(cx, |f, cx| f.set_value(String::new(), cx));

                        let dname = user_val
                            .get("displayName")
                            .and_then(|v| v.as_str())
                            .unwrap_or("User");
                        self.toast = Some(if added > 0 {
                            format!("Signed in as {} (+{} cloud games)", dname, added)
                        } else {
                            format!("Signed in as {}", dname)
                        });
                        self.toast_ticks = 0;

                        let api = self.api.clone();
                        let tx = self.bg_tx.clone();
                        runtime().spawn(async move {
                            let (data, chats) = tokio::join!(api.fetch_friends(), api.fetch_chats());
                            let _ = tx.send(BgEvent::FriendsLoaded(data));
                            let _ = tx.send(BgEvent::ChatsLoaded(chats));
                        });
                    }
                    Err(e) => {
                        self.auth_status = Some(format!("Sign in failed: {}", e));
                        self.toast = Some(format!("Sign in failed: {}", e));
                        self.toast_ticks = 0;
                    }
                }
            }
        }
    }

    fn open_browser_auth(&mut self, cx: &mut Context<Self>) {
        self.auth_status = Some("Browser opened — sign in and allow returning to Hydra, or paste the link/token below.".to_string());
        let tx = self.bg_tx.clone();
        runtime().spawn_blocking(move || {
            launcher::register_auth_protocol();
            let _ = launcher::open_external("https://auth.hydralauncher.gg/?lng=en");
            let _ = tx;
        });
        cx.notify();
    }

    fn submit_auth_token(&mut self, raw: String, cx: &mut Context<Self>) {
        if raw.trim().is_empty() {
            self.auth_status = Some("Paste the hydralauncher://auth?payload=... link or token first.".to_string());
            cx.notify();
            return;
        }
        self.auth_busy = true;
        self.auth_status = Some("Verifying account with Hydra...".to_string());
        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let res = api
                .complete_auth_from_input(&raw)
                .await
                .map_err(|e| format!("{:#}", e));
            let _ = tx.send(BgEvent::AuthCompleted(res));
        });
        cx.notify();
    }

    fn sign_out(&mut self, cx: &mut Context<Self>) {
        self.store.del(None, "auth");
        self.store.del(None, "user");
        self.friends = FriendsData::default();
        self.chats.clear();
        self.chat_messages.clear();
        self.img_paths.remove("avatar");
        if matches!(self.page, Page::Profile(_)) {
            self.page = Page::Home;
        }
        self.persist_store();
        self.toast = Some("Signed out".to_string());
        self.toast_ticks = 0;
        cx.notify();
    }

    fn persist_store(&mut self) {
        let _ = self.store.save();
        self.library_cache = self.store.build_library("visible");
        let snap = self.store.clone();
        let arc = self.store_arc.clone();
        runtime().spawn(async move {
            *arc.write().await = snap;
        });
    }

    fn ensure_releases_loaded(&mut self) {
        if !self.releases_loaded {
            self.releases = sources::load_cached(&data_dir());
            self.releases_loaded = true;
        }
    }

    fn reset_main_scroll(&mut self) {
        self.scroll_cur_y = 0.0;
        self.scroll_target_y = 0.0;
        self.scroll_animating = false;
        self.main_scroll.set_offset(point(px(0.), px(0.)));
    }

    fn handle_main_wheel(&mut self, ev: &ScrollWheelEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let dy: f32 = match ev.delta {
            ScrollDelta::Pixels(p) => f32::from(p.y),
            ScrollDelta::Lines(l) => l.y * 62.0,
        };
        let max_y = f32::from(self.main_scroll.max_offset().height).max(0.0);
        if !self.scroll_animating {
            self.scroll_cur_y = (-f32::from(self.main_scroll.offset().y)).clamp(0.0, max_y);
            self.scroll_target_y = self.scroll_cur_y;
        }
        self.scroll_target_y = (self.scroll_target_y - dy).clamp(0.0, max_y);
        if !self.scroll_animating {
            self.scroll_animating = true;
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(8)).await;
                    let keep = this.update(cx, |app, cx| {
                        let max_y = f32::from(app.main_scroll.max_offset().height).max(0.0);
                        app.scroll_target_y = app.scroll_target_y.clamp(0.0, max_y);
                        let diff = app.scroll_target_y - app.scroll_cur_y;
                        if diff.abs() < 0.35 {
                            app.scroll_cur_y = app.scroll_target_y;
                            app.main_scroll.set_offset(point(px(0.), px(-app.scroll_cur_y)));
                            app.scroll_animating = false;
                            cx.notify();
                            false
                        } else {
                            app.scroll_cur_y += diff * 0.22;
                            app.main_scroll.set_offset(point(px(0.), px(-app.scroll_cur_y)));
                            cx.notify();
                            true
                        }
                    });
                    if !matches!(keep, Ok(true)) {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    fn handle_chat_wheel(&mut self, ev: &ScrollWheelEvent, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let dy: f32 = match ev.delta {
            ScrollDelta::Pixels(p) => f32::from(p.y),
            ScrollDelta::Lines(l) => l.y * 56.0,
        };
        let max_y = f32::from(self.chat_scroll.max_offset().height).max(0.0);
        if !self.chat_scroll_animating {
            self.chat_scroll_cur_y = (-f32::from(self.chat_scroll.offset().y)).clamp(0.0, max_y);
            self.chat_scroll_target_y = self.chat_scroll_cur_y;
        }
        self.chat_scroll_target_y = (self.chat_scroll_target_y - dy).clamp(0.0, max_y);
        if !self.chat_scroll_animating {
            self.chat_scroll_animating = true;
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(8)).await;
                    let keep = this.update(cx, |app, cx| {
                        let max_y = f32::from(app.chat_scroll.max_offset().height).max(0.0);
                        app.chat_scroll_target_y = app.chat_scroll_target_y.clamp(0.0, max_y);
                        let diff = app.chat_scroll_target_y - app.chat_scroll_cur_y;
                        if diff.abs() < 0.35 {
                            app.chat_scroll_cur_y = app.chat_scroll_target_y;
                            app.chat_scroll.set_offset(point(px(0.), px(-app.chat_scroll_cur_y)));
                            app.chat_scroll_animating = false;
                            cx.notify();
                            false
                        } else {
                            app.chat_scroll_cur_y += diff * 0.24;
                            app.chat_scroll.set_offset(point(px(0.), px(-app.chat_scroll_cur_y)));
                            cx.notify();
                            true
                        }
                    });
                    if !matches!(keep, Ok(true)) {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    fn navigate(&mut self, target: Page, cx: &mut Context<Self>) {
        if target != self.page {
            self.prune_for_page(&target);
            self.history.push(self.page.clone());
            self.page = target.clone();
            self.reset_main_scroll();
        }
        self.ensure_page_images();
        match target {
            Page::Catalogue => {
                if self.catalogue_results.is_empty() && !self.loading_catalogue {
                    let q = self.catalogue_search.read(cx).value.clone();
                    self.run_catalogue_page(q, self.catalogue_page.max(1), cx);
                }
            }
            Page::Friends => {
                self.refresh_friends(cx);
            }
            Page::Chat(fid) => {
                let api = self.api.clone();
                let tx = self.bg_tx.clone();
                runtime().spawn(async move {
                    let chats = api.fetch_chats().await;
                    let _ = tx.send(BgEvent::ChatsLoaded(chats));
                });
                let chosen = fid
                    .or_else(|| self.chats.first().map(|c| c.friend_id.clone()))
                    .or_else(|| self.friends.friends.first().map(|f| f.id.clone()));
                if let Some(id) = chosen {
                    self.select_chat_friend(id, cx);
                }
            }
            Page::Profile(uid) => {
                self.load_profile(uid, cx);
            }
            _ => {}
        }
        cx.notify();
    }

    fn open_profile(&mut self, uid: String, cx: &mut Context<Self>) {
        self.navigate(Page::Profile(uid), cx);
    }

    fn load_profile(&mut self, uid: String, cx: &mut Context<Self>) {
        self.profile_target = uid.clone();
        self.profile_data = None;
        self.profile_loading = true;
        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let res = api.fetch_profile(&uid).await.map_err(|e| format!("{:#}", e));
            let _ = tx.send(BgEvent::ProfileLoaded(uid, res));
        });
        cx.notify();
    }

    fn open_chat(&mut self, friend_id: Option<String>, cx: &mut Context<Self>) {
        self.navigate(Page::Chat(friend_id), cx);
    }

    fn select_chat_friend(&mut self, fid: String, cx: &mut Context<Self>) {
        self.page = Page::Chat(Some(fid.clone()));
        self.chat_loading = true;
        self.chat_messages.clear();
        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let msgs = api.fetch_chat_messages(&fid).await;
            let _ = tx.send(BgEvent::ChatMessagesLoaded(fid, msgs));
        });
        cx.notify();
    }

    fn send_active_chat(&mut self, cx: &mut Context<Self>) {
        let fid = match &self.page {
            Page::Chat(Some(id)) => id.clone(),
            _ => return,
        };
        if self.chat_sending {
            return;
        }
        let body = self.chat_input.read(cx).value.trim().to_string();
        if body.is_empty() {
            return;
        }
        self.chat_input.update(cx, |f, cx| f.set_value(String::new(), cx));
        self.chat_sending = true;
        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let res = api.send_chat_message(&fid, &body).await.map_err(|e| format!("{:#}", e));
            let _ = tx.send(BgEvent::ChatSent(fid, res));
        });
        cx.notify();
    }

    fn select_featured(&mut self, idx: usize, cx: &mut Context<Self>) {
        if self.featured.is_empty() {
            return;
        }
        let max = self.featured.len().min(5);
        self.featured_idx = idx % max;
        if let Some(g) = self.featured.get(self.featured_idx).cloned() {
            if let Some(u) = g.hero_url() {
                self.request_image(format!("hero:{}", g.key()), u);
            }
        }
        cx.notify();
    }

    fn run_catalogue_page(&mut self, q: String, page: usize, cx: &mut Context<Self>) {
        let page = page.max(1);
        self.catalogue_page = page;
        self.loading_catalogue = true;
        self.img_paths.retain(|k, _| !k.starts_with("card:"));
        self.clear_img_cache = true;
        trim_heap();
        self.reset_main_scroll();
        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let cp = api.search_catalogue(&q, page, CATALOGUE_PER_PAGE).await;
            let _ = tx.send(BgEvent::CatalogueLoaded(page, cp));
        });
        cx.notify();
    }

    fn select_home_tab(&mut self, tab: HomeTab, cx: &mut Context<Self>) {
        self.home_tab = tab;
        self.loading_home = true;
        let slug = match tab {
            HomeTab::Hot => "hot",
            HomeTab::Weekly => "weekly",
            HomeTab::Achievements => "achievements",
        };
        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let list = api.fetch_home_tab(slug).await;
            let _ = tx.send(BgEvent::HomeTabLoaded(tab, list));
        });
        cx.notify();
    }

    fn sync_sources(&mut self, cx: &mut Context<Self>) {
        if self.syncing_sources {
            return;
        }
        self.syncing_sources = true;
        self.toast = Some("Syncing download sources...".to_string());
        let srcs = self.store.values(Some("downloadSources"));
        let dir = data_dir();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let (list, ok) = sources::sync_all(srcs, dir).await;
            let _ = tx.send(BgEvent::SourcesSynced(list, ok));
        });
        cx.notify();
    }

    fn open_game(
        &mut self,
        shop: String,
        oid: String,
        title: String,
        hero_hint: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let target = Page::GameDetails(shop.clone(), oid.clone(), title);
        self.prune_for_page(&target);
        self.reset_main_scroll();
        let key = format!("{}:{}", shop, oid);
        self.history.push(self.page.clone());
        self.page = target;
        self.detail_key = key.clone();
        self.detail_info = None;
        self.detail_loading = true;
        self.selected_shot = 0;
        self.show_dl_options = false;
        self.about_expanded = true;

        let (exe, wine, opts) = if let Some(g) = self.store.get(Some("games"), &key) {
            (
                g.get("executablePath").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                g.get("winePrefixPath").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                g.get("launchOptions").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            )
        } else {
            (String::new(), String::new(), String::new())
        };
        self.edit_exe.update(cx, |f, cx| f.set_value(exe, cx));
        self.edit_wine.update(cx, |f, cx| f.set_value(wine, cx));
        self.edit_opts.update(cx, |f, cx| f.set_value(opts, cx));

        if let Some(u) = hero_hint {
            self.request_image(format!("hero:{}", key), u);
        }

        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        let k2 = key;
        runtime().spawn(async move {
            let info = api.fetch_game_details(&shop, &oid).await;
            let _ = tx.send(BgEvent::GameDetailsLoaded(k2, info));
        });
        cx.notify();
    }

    fn open_download_modal(
        &mut self,
        game_key: Option<String>,
        title: String,
        source_name: String,
        file_size: String,
        cover_url: Option<String>,
        uris: Vec<String>,
        cx: &mut Context<Self>,
    ) {
        if uris.is_empty() {
            self.toast = Some("No working download links in this release".into());
            self.toast_ticks = 0;
            cx.notify();
            return;
        }
        let best_idx = uris
            .iter()
            .position(|u| u.starts_with("magnet:") || u.ends_with(".torrent"))
            .or_else(|| uris.iter().position(|u| u.to_lowercase().contains("pixeldrain.com")))
            .unwrap_or(0);

        let default_dir = self.store.get_downloads_path();
        self.dl_folder_input.update(cx, |f, cx| f.set_value(default_dir, cx));

        let resolved_cover = cover_url
            .or_else(|| {
                game_key.as_deref().and_then(|k| {
                    let stored = self.store.get(Some("games"), k);
                    stored
                        .as_ref()
                        .and_then(|g| {
                            g.get("libraryImageUrl")
                                .or_else(|| g.get("coverImageUrl"))
                                .or_else(|| g.get("libraryHeroImageUrl"))
                                .and_then(|v| v.as_str())
                                .map(String::from)
                        })
                        .or_else(|| {
                            let mut parts = k.split(':');
                            let shop = parts.next().unwrap_or("");
                            let oid = parts.next().unwrap_or("");
                            if shop == "steam" && !oid.is_empty() {
                                Some(format!(
                                    "https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/{}/header.jpg",
                                    oid
                                ))
                            } else {
                                None
                            }
                        })
                })
            })
            .or_else(|| {
                let tl = title.to_lowercase();
                self.library_cache
                    .iter()
                    .find(|g| {
                        g.get("title")
                            .and_then(|v| v.as_str())
                            .map(|t| !t.is_empty() && tl.contains(&t.to_lowercase()))
                            .unwrap_or(false)
                    })
                    .and_then(|g| {
                        g.get("libraryImageUrl")
                            .or_else(|| g.get("coverImageUrl"))
                            .and_then(|v| v.as_str())
                            .map(String::from)
                    })
            });

        let game_proton = game_key
            .as_deref()
            .and_then(|k| self.store.get(Some("games"), k))
            .and_then(|g| g.get("protonPath").and_then(|v| v.as_str()).map(String::from))
            .filter(|s| !s.trim().is_empty());
        let pref_proton = self
            .store
            .get_preferences()
            .get("defaultProtonPath")
            .and_then(|v| v.as_str())
            .map(String::from)
            .filter(|s| !s.trim().is_empty());
        let selected_proton = game_proton
            .or(pref_proton)
            .or_else(|| self.protons.first().map(|p| p.path.clone()))
            .unwrap_or_default();

        self.dl_modal = Some(PendingDownload {
            game_key,
            title,
            source_name,
            file_size,
            cover_url: resolved_cover,
            uris,
            selected_uri: best_idx,
            selected_proton,
        });
        cx.notify();
    }

    fn confirm_download_modal(&mut self, cx: &mut Context<Self>) {
        let Some(modal) = self.dl_modal.take() else {
            return;
        };
        let uri = modal
            .uris
            .get(modal.selected_uri)
            .or_else(|| modal.uris.first())
            .cloned()
            .unwrap_or_default();
        if uri.is_empty() {
            return;
        }
        let chosen_dir = self.dl_folder_input.read(cx).value.trim().to_string();
        let dir = if chosen_dir.is_empty() {
            self.store.get_downloads_path()
        } else {
            chosen_dir
        };

        #[cfg(target_os = "linux")]
        if !modal.selected_proton.is_empty() {
            if let Some(ref gk) = modal.game_key {
                if let Some(mut g) = self.store.get(Some("games"), gk) {
                    if let Some(o) = g.as_object_mut() {
                        o.insert("protonPath".into(), json!(modal.selected_proton));
                    }
                    self.store.put(Some("games"), gk, g);
                    self.persist_store();
                }
            }
        }

        self.start_download(modal.title, uri, modal.source_name, dir, modal.cover_url, cx);
    }

    fn start_download(
        &mut self,
        title: String,
        uri: String,
        source_name: String,
        dir: String,
        cover_url: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let id = self.next_dl_id;
        self.next_dl_id += 1;
        let is_torrent = uri.starts_with("magnet:") || uri.ends_with(".torrent");
        if let Some(ref cu) = cover_url {
            self.request_image(format!("dlcover:{}", id), cu.clone());
        }
        self.downloads.insert(
            0,
            DlTask {
                id,
                title: title.clone(),
                source_name,
                uri: uri.clone(),
                save_dir: dir.clone(),
                save_path: dir.clone(),
                is_torrent,
                torrent_id: None,
                downloaded: 0,
                total: None,
                speed_bps: 0.0,
                peers: 0,
                status: DlStatus::Downloading,
            },
        );
        self.navigate(Page::Downloads, cx);

        let (dl_tx, mut dl_rx) = mpsc::unbounded_channel::<DlEvent>();
        let bg_tx = self.bg_tx.clone();
        runtime().spawn(async move {
            while let Some(ev) = dl_rx.recv().await {
                let _ = bg_tx.send(BgEvent::Dl(ev));
            }
        });

        self.toast_ticks = 0;
        let eng = self.dl_engine.clone();
        if is_torrent {
            self.toast = Some(format!("Torrent started: {}", title));
            runtime().spawn(async move {
                eng.start_torrent(id, uri, dir, dl_tx).await;
            });
        } else {
            self.toast = Some(format!("Download started: {}", title));
            runtime().spawn(async move {
                eng.start_http(id, title, uri, dir, None, 0, dl_tx).await;
            });
        }
        cx.notify();
    }

    fn pause_download(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(t) = self.downloads.iter_mut().find(|x| x.id == id) {
            if t.status != DlStatus::Downloading {
                return;
            }
            t.status = DlStatus::Paused;
            t.speed_bps = 0.0;
            let eng = self.dl_engine.clone();
            if t.is_torrent {
                if let Some(tid) = t.torrent_id {
                    runtime().spawn(async move { eng.pause(tid).await });
                }
            } else {
                runtime().spawn(async move { eng.pause_http(id).await });
            }
            self.toast = Some(format!("Paused: {}", t.title));
            self.toast_ticks = 0;
        }
        cx.notify();
    }

    fn resume_download(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(t) = self.downloads.iter_mut().find(|x| x.id == id) else {
            return;
        };
        if !matches!(t.status, DlStatus::Paused | DlStatus::Failed(_)) {
            return;
        }
        t.status = DlStatus::Downloading;
        let eng = self.dl_engine.clone();
        if t.is_torrent {
            if let Some(tid) = t.torrent_id {
                runtime().spawn(async move { eng.resume(tid).await });
            }
        } else {
            let title = t.title.clone();
            let uri = t.uri.clone();
            let dir = t.save_dir.clone();
            let existing = if t.save_path != t.save_dir {
                Some(t.save_path.clone())
            } else {
                None
            };
            let resume_from = t.downloaded;
            let (dl_tx, mut dl_rx) = mpsc::unbounded_channel::<DlEvent>();
            let bg_tx = self.bg_tx.clone();
            runtime().spawn(async move {
                while let Some(ev) = dl_rx.recv().await {
                    let _ = bg_tx.send(BgEvent::Dl(ev));
                }
            });
            runtime().spawn(async move {
                eng.start_http(id, title, uri, dir, existing, resume_from, dl_tx).await;
            });
        }
        self.toast = Some("Download resumed".into());
        self.toast_ticks = 0;
        cx.notify();
    }

    fn stop_and_delete_download(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(pos) = self.downloads.iter().position(|x| x.id == id) {
            let rem = self.downloads.remove(pos);
            let eng = self.dl_engine.clone();
            if rem.is_torrent {
                if let Some(tid) = rem.torrent_id {
                    runtime().spawn(async move { eng.remove(tid, true).await });
                }
            } else {
                let fp = rem.save_path.clone();
                let sd = rem.save_dir.clone();
                runtime().spawn(async move { eng.stop_and_delete_http(id, fp, sd).await });
            }
            self.img_paths.remove(&format!("dlcover:{}", id));
            self.toast = Some(format!("Stopped & deleted files: {}", rem.title));
            self.toast_ticks = 0;
        }
        cx.notify();
    }

    fn remove_download_keep_files(&mut self, id: u64, cx: &mut Context<Self>) {
        if let Some(pos) = self.downloads.iter().position(|x| x.id == id) {
            let rem = self.downloads.remove(pos);
            let eng = self.dl_engine.clone();
            if rem.is_torrent {
                if let Some(tid) = rem.torrent_id {
                    runtime().spawn(async move { eng.remove(tid, false).await });
                }
            } else {
                runtime().spawn(async move { eng.pause_http(id).await });
            }
            self.img_paths.remove(&format!("dlcover:{}", id));
        }
        cx.notify();
    }

    fn remove_from_library(&mut self, key: &str, cx: &mut Context<Self>) {
        if let Some(mut g) = self.store.get(Some("games"), key) {
            let title = g.get("title").and_then(|v| v.as_str()).unwrap_or("Game").to_string();
            if let Some(o) = g.as_object_mut() {
                o.insert("isDeleted".into(), json!(true));
            }
            self.store.put(Some("games"), key, g);
            self.persist_store();
            self.toast = Some(format!("Removed {} from Library", title));
            self.toast_ticks = 0;
            cx.notify();
        }
    }

    fn delete_game_files(&mut self, confirm: DeleteFilesConfirm, cx: &mut Context<Self>) {
        let p = std::path::PathBuf::from(&confirm.folder_path);
        let dl_root = std::path::PathBuf::from(self.store.get_downloads_path());
        let safe = p.exists()
            && p.parent().is_some()
            && p != dl_root
            && confirm.folder_path.len() > 8;
        if safe {
            let res = if p.is_dir() {
                std::fs::remove_dir_all(&p)
            } else {
                std::fs::remove_file(&p)
            };
            match res {
                Ok(_) => {
                    if let Some(mut g) = self.store.get(Some("games"), &confirm.game_key) {
                        if let Some(o) = g.as_object_mut() {
                            o.insert("executablePath".into(), Value::Null);
                            o.insert("isDeleted".into(), json!(true));
                        }
                        self.store.put(Some("games"), &confirm.game_key, g);
                        self.persist_store();
                    }
                    self.toast = Some(format!("Deleted files for {}", confirm.title));
                }
                Err(e) => {
                    self.toast = Some(format!("Delete failed: {}", e));
                }
            }
        } else {
            self.toast = Some("Refused unsafe path deletion".into());
        }
        self.toast_ticks = 0;
        cx.notify();
    }

    fn lookup_or_add_friend(&mut self, raw: String, cx: &mut Context<Self>) {
        let q = raw.trim().to_string();
        if q.is_empty() {
            return;
        }
        self.friend_lookup_busy = true;
        self.friend_lookup = None;
        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let found = api.lookup_user(&q).await;
            let _ = tx.send(BgEvent::FriendLookupLoaded(found));
        });
        cx.notify();
    }

    fn send_friend_request_code(&mut self, code: String, cx: &mut Context<Self>) {
        let c = code.trim().to_string();
        if c.is_empty() {
            return;
        }
        if c == self.my_user_id() {
            self.toast = Some("You cannot add yourself".into());
            self.toast_ticks = 0;
            cx.notify();
            return;
        }
        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let res = api
                .send_friend_request(&c)
                .await
                .map(|_| "Friend request sent!".to_string())
                .map_err(|e| format!("{:#}", e));
            let _ = tx.send(BgEvent::FriendActionDone(res));
        });
        self.friend_code_input.update(cx, |f, cx| f.set_value(String::new(), cx));
        cx.notify();
    }

    fn respond_friend_req(&mut self, uid: String, accept: bool, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let msg = if accept {
                "Friend request accepted!".to_string()
            } else {
                "Friend request declined".to_string()
            };
            let res = api
                .respond_friend_request(&uid, accept)
                .await
                .map(|_| msg)
                .map_err(|e| format!("{:#}", e));
            let _ = tx.send(BgEvent::FriendActionDone(res));
        });
        cx.notify();
    }

    fn cancel_friend_req(&mut self, uid: String, cx: &mut Context<Self>) {
        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let res = api
                .cancel_friend_request(&uid)
                .await
                .map(|_| "Request canceled".to_string())
                .map_err(|e| format!("{:#}", e));
            let _ = tx.send(BgEvent::FriendActionDone(res));
        });
        cx.notify();
    }

    fn refresh_friends(&mut self, cx: &mut Context<Self>) {
        self.loading_friends = true;
        let api = self.api.clone();
        let tx = self.bg_tx.clone();
        runtime().spawn(async move {
            let data = api.fetch_friends().await;
            let _ = tx.send(BgEvent::FriendsLoaded(data));
        });
        cx.notify();
    }

    fn render_avatar(
        &self,
        key: &str,
        initial: &str,
        sz: f32,
        radius: f32,
        online: Option<bool>,
    ) -> impl IntoElement {
        let inner = if let Some(p) = self.img_paths.get(key) {
            div()
                .size_full()
                .rounded(px(radius))
                .overflow_hidden()
                .bg(rgb(0x1c1c23))
                .border_1()
                .border_color(rgba(0xffffff22))
                .child(img(p.clone()).size_full().object_fit(ObjectFit::Cover))
        } else {
            div()
                .size_full()
                .rounded(px(radius))
                .bg(rgb(0x1f1f27))
                .border_1()
                .border_color(rgba(0xffffff1a))
                .flex()
                .items_center()
                .justify_center()
                .text_sm()
                .font_weight(FontWeight::BOLD)
                .text_color(rgb(0xf0f1f7))
                .child(initial.to_string())
        };

        div()
            .relative()
            .size(px(sz))
            .flex_shrink_0()
            .child(inner)
            .when_some(online, |el, is_on| {
                el.child(
                    div()
                        .absolute()
                        .bottom(px(-2.))
                        .right(px(-2.))
                        .size(px(11.))
                        .rounded_full()
                        .border_2()
                        .border_color(rgb(0x0c0c10))
                        .bg(if is_on { rgb(0x42d392) } else { rgb(0x525561) }),
                )
            })
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let my_id = self.my_user_id();
        let has_account = !my_id.is_empty();
        let user_name = self
            .store
            .get(None, "user")
            .and_then(|u| u.get("displayName").and_then(|v| v.as_str()).map(String::from))
            .unwrap_or_else(|| "Guest".to_string());
        let initial = user_name
            .chars()
            .next()
            .unwrap_or('G')
            .to_uppercase()
            .to_string();

        let my_profile_active = has_account && matches!(&self.page, Page::Profile(uid) if uid == &my_id);
        let active_dl = self
            .downloads
            .iter()
            .filter(|d| d.status == DlStatus::Downloading)
            .count();

        let nav_item = |id: &'static str, icon: &'static str, label: String, badge: Option<String>, target: Page, active: bool| {
            div()
                .id(id)
                .relative()
                .flex()
                .items_center()
                .justify_between()
                .w_full()
                .pl_3()
                .pr_3()
                .py(px(9.))
                .rounded(px(7.))
                .cursor_pointer()
                .bg(if active { rgba(0xffffff16) } else { rgba(0x00000000) })
                .text_color(if active { rgb(0xffffff) } else { rgb(0x9699a6) })
                .hover(|s| s.bg(rgba(0xffffff0e)).text_color(rgb(0xf0f1f7)))
                .on_click(cx.listener(move |this, _, _, cx| this.navigate(target.clone(), cx)))
                .when(active, |el| {
                    el.child(
                        div()
                            .absolute()
                            .left_0()
                            .top(px(7.))
                            .bottom(px(7.))
                            .w(px(3.))
                            .rounded(px(99.))
                            .bg(rgb(0xf0f1f7)),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .text_sm()
                        .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                        .child(div().w(px(18.)).text_center().child(icon))
                        .child(label),
                )
                .when_some(badge, |el, b| {
                    el.child(
                        div()
                            .px_2()
                            .py(px(1.))
                            .rounded(px(5.))
                            .bg(if active { rgba(0xffffff22) } else { rgba(0xffffff12) })
                            .text_xs()
                            .text_color(rgb(0xdadbe1))
                            .child(b),
                    )
                })
        };

        let my_id_click = my_id.clone();

        div()
            .flex()
            .flex_col()
            .w(px(236.))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(0x09090b))
            .p_4()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_1()
                    .when(self.logo_path.exists(), |el| {
                        el.child(
                            img(self.logo_path.clone())
                                .size(px(22.))
                                .object_fit(ObjectFit::Contain),
                        )
                    })
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(0xf5f5f7))
                            .child("HYDRA"),
                    )
                    .child(
                        div()
                            .px(px(6.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(rgba(0xfacc1524))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xfacc15))
                            .child("LITE"),
                    ),
            )
            .child(
                div()
                    .id("sidebar-profile")
                    .flex()
                    .items_center()
                    .gap_3()
                    .p(px(10.))
                    .rounded(px(9.))
                    .bg(if my_profile_active { rgb(0x1b1b22) } else { rgb(0x121217) })
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x1a1a22)))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if my_id_click.is_empty() {
                            this.show_auth_modal = true;
                            this.auth_status = None;
                            cx.notify();
                        } else {
                            this.open_profile(my_id_click.clone(), cx);
                        }
                    }))
                    .child(self.render_avatar("avatar", &initial, 40., 6., Some(has_account)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .flex_1()
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xf5f5f7))
                                    .overflow_hidden().whitespace_nowrap()
                                    .child(user_name),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(if has_account { rgb(0x8a8d9a) } else { rgb(0xfacc15) })
                                    .child(if has_account { "View Profile ›" } else { "Sign in ›" }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(nav_item("nav-home", "⌂", "Home".into(), None, Page::Home, self.page == Page::Home))
                    .child(nav_item(
                        "nav-cat",
                        "⊞",
                        "Catalogue".into(),
                        None,
                        Page::Catalogue,
                        self.page == Page::Catalogue,
                    ))
                    .child(nav_item(
                        "nav-lib",
                        "▤",
                        "Library".into(),
                        Some(self.library_cache.len().to_string()),
                        Page::Library,
                        self.page == Page::Library,
                    ))
                    .child(nav_item(
                        "nav-dl",
                        "↓",
                        "Downloads".into(),
                        (active_dl > 0).then(|| active_dl.to_string()),
                        Page::Downloads,
                        self.page == Page::Downloads,
                    ))
                    .child(nav_item(
                        "nav-set",
                        "⚙",
                        "Settings".into(),
                        None,
                        Page::Settings,
                        self.page == Page::Settings,
                    )),
            )
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let title = match &self.page {
            Page::Home => "Home".to_string(),
            Page::Catalogue => "Catalogue".to_string(),
            Page::Library => "Library".to_string(),
            Page::GameDetails(_, _, t) => t.clone(),
            Page::Downloads => "Downloads".to_string(),
            Page::Friends => "Friends".to_string(),
            Page::Chat(_) => "Messages".to_string(),
            Page::Profile(_) => self
                .profile_data
                .as_ref()
                .map(|p| p.display_name.clone())
                .unwrap_or_else(|| "Profile".to_string()),
            Page::Settings => "Settings".to_string(),
        };

        let unread_chats: u64 = self.chats.iter().map(|c| c.unread_count).sum();
        let on_chat = matches!(self.page, Page::Chat(..));
        let on_friends = self.page == Page::Friends;

        div()
            .flex()
            .items_center()
            .justify_between()
            .w_full()
            .h(px(58.))
            .flex_shrink_0()
            .px_6()
            .bg(rgb(0x0f0f13))
            .border_b_1()
            .border_color(rgba(0xffffff12))
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .min_w_0()
                    .child(
                        div()
                            .id("btn-back")
                            .flex()
                            .items_center()
                            .justify_center()
                            .size(px(32.))
                            .flex_shrink_0()
                            .rounded(px(7.))
                            .bg(rgb(0x181822))
                            .text_sm()
                            .text_color(rgb(0xdadbe1))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x252534)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let prev = this.history.pop().unwrap_or(Page::Home);
                                this.prune_for_page(&prev);
                                this.page = prev.clone();
                                this.reset_main_scroll();
                                this.ensure_page_images();
                                if let Page::Profile(uid) = prev {
                                    if this.profile_target != uid {
                                        this.load_profile(uid, cx);
                                    }
                                }
                                cx.notify();
                            }))
                            .child("←"),
                    )
                    .child(
                        div()
                            .text_base()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xf5f5f7))
                            .overflow_hidden().whitespace_nowrap()
                            .child(title),
                    ),
            )
            .child(div().w(px(360.)).child(self.global_search.clone()))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .id("hdr-chat")
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py(px(6.))
                            .rounded(px(7.))
                            .bg(if on_chat { rgb(0x262636) } else { rgb(0x181822) })
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(0xf0f1f7))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x252534)))
                            .on_click(cx.listener(|this, _, _, cx| this.open_chat(None, cx)))
                            .child(self.render_chat_icon(false))
                            .child("Chat")
                            .when(unread_chats > 0, |el| {
                                el.child(
                                    div()
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(rgb(0x3ed598))
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(0x0a0a0d))
                                        .child(unread_chats.to_string()),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("hdr-friends")
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py(px(6.))
                            .rounded(px(7.))
                            .bg(if on_friends { rgb(0x262636) } else { rgb(0x181822) })
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(0xf0f1f7))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x252534)))
                            .on_click(cx.listener(|this, _, _, cx| this.navigate(Page::Friends, cx)))
                            .child(div().text_color(rgb(0x3ed598)).child("●"))
                            .child(format!("Friends ({})", self.friends.online_count))
                            .when(self.friends.request_count > 0, |el| {
                                el.child(
                                    div()
                                        .px(px(5.))
                                        .py(px(1.))
                                        .rounded(px(4.))
                                        .bg(rgb(0xfacc15))
                                        .text_xs()
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(rgb(0x0a0a0d))
                                        .child(format!("+{}", self.friends.request_count)),
                                )
                            }),
                    ),
            )
    }

    fn render_hydra_card(
        &self,
        id: String,
        game: &CatalogueGame,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let img_key = format!("card:{}", game.key());
        let shop = game.shop.clone();
        let oid = game.object_id.clone();
        let title = game.title.clone();
        let hero = game.hero_url();
        let genres: Vec<String> = game.genres.iter().take(2).cloned().collect();

        let mut genre_row = div().flex().items_center().gap(px(6.));
        for g in genres {
            genre_row = genre_row.child(
                div()
                    .px(px(7.))
                    .py(px(1.))
                    .rounded(px(4.))
                    .bg(rgba(0xffffff16))
                    .text_xs()
                    .text_color(rgb(0xc8cad4))
                    .child(g),
            );
        }

        div()
            .id(SharedString::from(id))
            .relative()
            .h(px(214.))
            .rounded(px(11.))
            .overflow_hidden()
            .bg(rgb(0x14141d))
            .cursor_pointer()
            .hover(|s| s.bg(rgb(0x1d1d29)))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_game(shop.clone(), oid.clone(), title.clone(), hero.clone(), cx);
            }))
            .when_some(self.img_paths.get(&img_key), |el, path| {
                el.child(img(path.clone()).size_full().object_fit(ObjectFit::Cover))
            })
            .child(div().absolute().inset_0().bg(linear_gradient(
                180.,
                linear_color_stop(rgba(0x00000000), 0.25),
                linear_color_stop(rgba(0x08080cf2), 1.0),
            )))
            .child(
                div()
                    .absolute()
                    .bottom_0()
                    .left_0()
                    .right_0()
                    .p_3()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(px(5.))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .text_sm()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0xffffff))
                            .overflow_hidden().whitespace_nowrap()
                            .child(game.title.clone()),
                    )
                    .when(!game.genres.is_empty(), |el| el.child(genre_row)),
            )
    }

    fn render_home(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div().flex().flex_col().w_full().min_w_0().p_6().gap_6();

        if let Some(hero) = self.featured.get(self.featured_idx).or_else(|| self.featured.first()) {
            let hero_key = format!("hero:{}", hero.key());
            let shop = hero.shop.clone();
            let oid = hero.object_id.clone();
            let title = hero.title.clone();
            let hero_u = hero.hero_url();
            let desc: String = hero
                .description
                .as_deref()
                .unwrap_or("")
                .chars()
                .take(200)
                .collect();

            let mut dots = div().flex().items_center().gap_2();
            for i in 0..self.featured.len().min(5) {
                let active = i == self.featured_idx;
                dots = dots.child(
                    div()
                        .id(SharedString::from(format!("hero-dot-{}", i)))
                        .w(px(if active { 26. } else { 8. }))
                        .h(px(6.))
                        .rounded(px(99.))
                        .bg(if active { rgb(0xf0f1f7) } else { rgba(0xffffff38) })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _, _, cx| this.select_featured(i, cx))),
                );
            }

            let next_idx = self.featured_idx + 1;

            let banner = div()
                .relative()
                .w_full()
                .h(px(345.))
                .rounded(px(14.))
                .overflow_hidden()
                .bg(rgb(0x13131b))
                .when_some(self.img_paths.get(&hero_key), |el, p| {
                    el.child(img(p.clone()).size_full().object_fit(ObjectFit::Cover))
                })
                .child(div().absolute().inset_0().bg(linear_gradient(
                    90.,
                    linear_color_stop(rgba(0x09090cf6), 0.0),
                    linear_color_stop(rgba(0x09090c18), 0.72),
                )))
                .child(div().absolute().inset_0().bg(linear_gradient(
                    180.,
                    linear_color_stop(rgba(0x00000000), 0.48),
                    linear_color_stop(rgba(0x09090cf2), 1.0),
                )))
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .p_7()
                        .flex()
                        .flex_col()
                        .justify_end()
                        .min_w_0()
                        .gap_3()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .px_2()
                                        .py(px(2.))
                                        .rounded(px(4.))
                                        .bg(rgba(0xffffff1c))
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xf0f1f7))
                                        .child("FEATURED"),
                                ),
                        )
                        .child(
                            div()
                                .text_2xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0xffffff))
                                .child(hero.title.clone()),
                        )
                        .child(
                            div()
                                .w_full()
                                .max_w(px(580.))
                                .min_w_0()
                                .whitespace_normal()
                                .line_height(px(20.))
                                .text_sm()
                                .text_color(rgb(0xc8cad4))
                                .child(desc),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .pt_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .id("hero-see-details")
                                                .px_5()
                                                .py_2()
                                                .rounded(px(7.))
                                                .bg(rgb(0xf0f1f7))
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(0x0a0a0c))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(rgb(0xffffff)))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.open_game(
                                                        shop.clone(),
                                                        oid.clone(),
                                                        title.clone(),
                                                        hero_u.clone(),
                                                        cx,
                                                    );
                                                }))
                                                .child("See Details  →"),
                                        )
                                        .child(
                                            div()
                                                .id("hero-next")
                                                .px_3()
                                                .py_2()
                                                .rounded(px(7.))
                                                .bg(rgba(0xffffff14))
                                                .border_1()
                                                .border_color(rgba(0xffffff20))
                                                .text_sm()
                                                .text_color(rgb(0xf0f1f7))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(rgba(0xffffff22)))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.select_featured(next_idx, cx);
                                                }))
                                                .child("Next ›"),
                                        ),
                                )
                                .child(dots),
                        ),
                );
            root = root.child(banner);
        }

        let pill = |id: &'static str, lbl: &'static str, tab: HomeTab| {
            let active = self.home_tab == tab;
            div()
                .id(id)
                .px_4()
                .py_2()
                .rounded(px(8.))
                .bg(if active { rgb(0xf2f3f8) } else { rgb(0x15151e) })
                .text_sm()
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(if active { rgb(0x0a0a0d) } else { rgb(0xc8cad4) })
                .cursor_pointer()
                .hover(|s| {
                    if active {
                        s.bg(rgb(0xffffff))
                    } else {
                        s.bg(rgb(0x21212e))
                    }
                })
                .on_click(cx.listener(move |this, _, _, cx| this.select_home_tab(tab, cx)))
                .child(lbl)
        };

        root = root.child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(pill("tab-hot", "Trending", HomeTab::Hot))
                .child(pill("tab-week", "Weekly", HomeTab::Weekly))
                .child(pill("tab-ach", "Achievements", HomeTab::Achievements)),
        );

        if self.loading_home {
            root = root.child(div().text_sm().text_color(rgb(0x848794)).child("Loading games..."));
        } else {
            let mut grid = div().grid().grid_cols(3).gap_4().w_full();
            for (i, g) in self.home_games.iter().take(12).enumerate() {
                grid = grid.child(self.render_hydra_card(format!("home-card-{}", i), g, cx));
            }
            root = root.child(grid);
        }

        root
    }

    fn goto_catalogue_page(&mut self, is_api: bool, target_p: usize, cx: &mut Context<Self>) {
        if is_api {
            let q = self.catalogue_search.read(cx).value.clone();
            self.run_catalogue_page(q, target_p, cx);
        } else {
            self.sources_page = target_p;
            self.reset_main_scroll();
            cx.notify();
        }
    }

    fn render_pagination(
        &self,
        current: usize,
        total_pages: usize,
        total_items: usize,
        unit: &str,
        is_api: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let total_pages = total_pages.max(1);
        let current = current.clamp(1, total_pages);

        let nav_btn = |id: String, lbl: String, target_p: usize, enabled: bool, cx: &mut Context<Self>| {
            div()
                .id(SharedString::from(id))
                .px_3()
                .py(px(6.))
                .rounded(px(7.))
                .bg(if enabled { rgb(0x181823) } else { rgb(0x111118) })
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(if enabled { rgb(0xe8e9f2) } else { rgb(0x525563) })
                .when(enabled, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(rgb(0x252535)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.goto_catalogue_page(is_api, target_p, cx);
                        }))
                })
                .child(lbl)
        };

        let mut pages = div().flex().items_center().flex_wrap().gap(px(6.));
        pages = pages
            .child(nav_btn("pg-first".into(), "« 1".into(), 1, current > 1, cx))
            .child(nav_btn(
                "pg-prev".into(),
                "‹ Prev".into(),
                current.saturating_sub(1).max(1),
                current > 1,
                cx,
            ));

        let start = current.saturating_sub(2).max(1);
        let end = (start + 4).min(total_pages);
        let start = end.saturating_sub(4).max(1);

        for p in start..=end {
            let active = p == current;
            pages = pages.child(
                div()
                    .id(SharedString::from(format!("pg-num-{}", p)))
                    .px_3()
                    .py(px(6.))
                    .rounded(px(7.))
                    .bg(if active { rgb(0xf2f3f8) } else { rgb(0x181823) })
                    .text_xs()
                    .font_weight(if active { FontWeight::BOLD } else { FontWeight::MEDIUM })
                    .text_color(if active { rgb(0x0a0a0d) } else { rgb(0xdadbe1) })
                    .cursor_pointer()
                    .hover(|s| if active { s.bg(rgb(0xffffff)) } else { s.bg(rgb(0x252535)) })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.goto_catalogue_page(is_api, p, cx);
                    }))
                    .child(format_num(p)),
            );
        }

        pages = pages
            .child(nav_btn(
                "pg-next".into(),
                "Next ›".into(),
                (current + 1).min(total_pages),
                current < total_pages,
                cx,
            ))
            .child(nav_btn(
                "pg-last".into(),
                format!("{} »", format_num(total_pages)),
                total_pages,
                current < total_pages,
                cx,
            ));

        div()
            .flex()
            .items_center()
            .justify_between()
            .flex_wrap()
            .gap_3()
            .w_full()
            .pt_2()
            .child(pages)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().w(px(84.)).child(self.page_jump.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x8e919d))
                            .child(format!(
                                "Page {} / {}  •  {} {}",
                                format_num(current),
                                format_num(total_pages),
                                format_num(total_items),
                                unit
                            )),
                    ),
            )
    }

    fn render_catalogue(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div().flex().flex_col().w_full().min_w_0().p_6().gap_5();

        let mode_btn = |id: &'static str, lbl: String, m: CatalogueMode| {
            let active = self.catalogue_mode == m;
            div()
                .id(id)
                .px_4()
                .py_2()
                .rounded(px(8.))
                .bg(if active { rgb(0xf2f3f8) } else { rgb(0x15151e) })
                .text_sm()
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(if active { rgb(0x0a0a0d) } else { rgb(0xc8cad4) })
                .cursor_pointer()
                .hover(|s| if active { s.bg(rgb(0xffffff)) } else { s.bg(rgb(0x21212e)) })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.catalogue_mode = m;
                    this.reset_main_scroll();
                    if m == CatalogueMode::LocalSources {
                        this.ensure_releases_loaded();
                        if this.releases.is_empty() {
                            this.sync_sources(cx);
                        }
                    }
                    cx.notify();
                }))
                .child(lbl)
        };

        let cat_lbl = if self.catalogue_total > 0 {
            format!("All Games ({})", format_num(self.catalogue_total))
        } else {
            "All Games".to_string()
        };
        let src_lbl = if self.releases_loaded {
            format!("Working Links ({})", format_num(self.releases.len()))
        } else {
            "Working Links".to_string()
        };

        root = root.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(mode_btn("cat-api", cat_lbl, CatalogueMode::HydraApi))
                        .child(mode_btn("cat-src", src_lbl, CatalogueMode::LocalSources)),
                )
                .child(
                    div()
                        .id("cat-sync")
                        .px_4()
                        .py_2()
                        .rounded(px(8.))
                        .bg(rgb(0x181822))
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(0xf0f1f7))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x252534)))
                        .on_click(cx.listener(|this, _, _, cx| this.sync_sources(cx)))
                        .child(if self.syncing_sources { "Syncing..." } else { "Sync Sources" }),
                ),
        );

        root = root.child(
            div()
                .flex()
                .items_center()
                .gap_3()
                .w_full()
                .min_w_0()
                .child(div().flex_1().min_w_0().child(self.catalogue_search.clone()))
                .child(
                    div()
                        .id("cat-search-btn")
                        .flex_shrink_0()
                        .px_5()
                        .py_2()
                        .rounded(px(8.))
                        .bg(rgb(0xf2f3f8))
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0x0a0a0d))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0xffffff)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if this.catalogue_mode == CatalogueMode::HydraApi {
                                let q = this.catalogue_search.read(cx).value.clone();
                                this.run_catalogue_page(q, 1, cx);
                            } else {
                                this.ensure_releases_loaded();
                                this.sources_page = 1;
                                this.reset_main_scroll();
                                cx.notify();
                            }
                        }))
                        .child("Search"),
                ),
        );

        match self.catalogue_mode {
            CatalogueMode::HydraApi => {
                let total_pages = self.catalogue_total.div_ceil(CATALOGUE_PER_PAGE).max(1);
                if self.loading_catalogue {
                    root = root.child(
                        div()
                            .py_6()
                            .text_sm()
                            .text_color(rgb(0x848794))
                            .child(format!("Loading page {}...", format_num(self.catalogue_page))),
                    );
                } else {
                    let mut grid = div().grid().grid_cols(3).gap_4().w_full();
                    for (i, g) in self.catalogue_results.iter().take(CATALOGUE_PER_PAGE).enumerate() {
                        grid = grid.child(self.render_hydra_card(format!("cat-card-{}", i), g, cx));
                    }
                    root = root.child(grid);
                    if self.catalogue_total > 0 {
                        root = root.child(self.render_pagination(
                            self.catalogue_page,
                            total_pages,
                            self.catalogue_total,
                            "games",
                            true,
                            cx,
                        ));
                    }
                }
            }
            CatalogueMode::LocalSources => {
                let q = self.catalogue_search.read(cx).value.clone();
                let hits = sources::search_all(&self.releases, &q);
                let total = hits.len();
                let total_pages = total.div_ceil(SOURCES_PER_PAGE).max(1);
                let cur_p = self.sources_page.clamp(1, total_pages);
                let start = (cur_p - 1) * SOURCES_PER_PAGE;

                if self.releases.is_empty() {
                    root = root.child(
                        div()
                            .text_sm()
                            .text_color(rgb(0x848794))
                            .child("Click 'Sync Sources' to load working download links."),
                    );
                } else {
                    let mut list = div().flex().flex_col().gap_2().w_full();
                    for (i, r) in hits.into_iter().skip(start).take(SOURCES_PER_PAGE).enumerate() {
                        let uris = r.uris.clone();
                        let is_mag = uris.iter().any(|u| u.starts_with("magnet:") || u.ends_with(".torrent"));
                        let title = r.title.clone();
                        let sname = r.source_name.clone();
                        let fsize = r.file_size.clone().unwrap_or_else(|| "Unknown size".into());
                        let fsize_c = fsize.clone();
                        let badge_lbl = if is_mag { "TORRENT" } else { "PIXELDRAIN" };
                        list = list.child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .px_4()
                                .py_3()
                                .rounded(px(9.))
                                .bg(rgb(0x14141d))
                                .hover(|s| s.bg(rgb(0x1b1b27)))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(2.))
                                        .min_w_0()
                                        .flex_1()
                                        .child(div().text_sm().text_color(rgb(0xf5f5f7)).overflow_hidden().whitespace_nowrap().child(title.clone()))
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(0x848794))
                                                .child(format!("{}  •  {}", sname, fsize)),
                                        ),
                                )
                                .child(
                                    div()
                                        .px_2()
                                        .py(px(2.))
                                        .rounded(px(4.))
                                        .bg(if is_mag { rgba(0x3ed59824) } else { rgba(0xdadbe120) })
                                        .text_xs()
                                        .text_color(if is_mag { rgb(0x3ed598) } else { rgb(0xdadbe1) })
                                        .child(badge_lbl),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("src-dl-{}", i)))
                                        .px_4()
                                        .py(px(6.))
                                        .rounded(px(6.))
                                        .bg(rgb(0xf2f3f8))
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0x0a0a0d))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0xffffff)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.open_download_modal(
                                                None,
                                                title.clone(),
                                                sname.clone(),
                                                fsize_c.clone(),
                                                None,
                                                uris.clone(),
                                                cx,
                                            );
                                        }))
                                        .child("Download"),
                                ),
                        );
                    }
                    root = root.child(list).child(self.render_pagination(
                        cur_p,
                        total_pages,
                        total,
                        "releases",
                        false,
                        cx,
                    ));
                }
            }
        }

        root
    }

    fn render_library(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let total_games = self.library_cache.len();
        let fav_count = self
            .library_cache
            .iter()
            .filter(|g| g.get("isFavorite").and_then(|v| v.as_bool()).unwrap_or(false))
            .count();
        let inst_count = self
            .library_cache
            .iter()
            .filter(|g| {
                g.get("executablePath")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.is_empty())
                    .unwrap_or(false)
            })
            .count();

        let q = self.library_search.read(cx).value.trim().to_lowercase();
        let filtered: Vec<&Value> = self
            .library_cache
            .iter()
            .filter(|g| {
                let fav = g.get("isFavorite").and_then(|v| v.as_bool()).unwrap_or(false);
                let inst = g
                    .get("executablePath")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                let pass = match self.library_filter {
                    LibraryFilter::All => true,
                    LibraryFilter::Favorites => fav,
                    LibraryFilter::Installed => inst,
                };
                pass && (q.is_empty()
                    || g.get("title")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_lowercase()
                        .contains(&q))
            })
            .collect();

        let fpill = |id: &'static str, lbl: String, f: LibraryFilter| {
            let active = self.library_filter == f;
            div()
                .id(id)
                .px_4()
                .py(px(6.))
                .rounded(px(8.))
                .bg(if active { rgb(0xf2f3f8) } else { rgb(0x15151e) })
                .text_xs()
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(if active { rgb(0x0a0a0d) } else { rgb(0xc8cad4) })
                .cursor_pointer()
                .hover(|s| if active { s.bg(rgb(0xffffff)) } else { s.bg(rgb(0x21212e)) })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.library_filter = f;
                    cx.notify();
                }))
                .child(lbl)
        };

        let mut grid = div().grid().grid_cols(4).gap_4().w_full();
        for (i, g) in filtered.into_iter().enumerate() {
            let id = g.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let shop = g.get("shop").and_then(|v| v.as_str()).unwrap_or("steam").to_string();
            let oid = g.get("objectId").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let title = g.get("title").and_then(|v| v.as_str()).unwrap_or("Game").to_string();
            let hero = g
                .get("libraryHeroImageUrl")
                .or_else(|| g.get("libraryImageUrl"))
                .and_then(|v| v.as_str())
                .map(String::from);
            let mins = g.get("playTimeInMilliseconds").and_then(|v| v.as_u64()).unwrap_or(0) / 60_000;
            let pt = format_playtime_mins(mins);
            let fav = g.get("isFavorite").and_then(|v| v.as_bool()).unwrap_or(false);
            let exe_path = g
                .get("executablePath")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let ready = exe_path.is_some();
            let cover_key = format!("cover:{}", id);
            let title_c = title.clone();
            let title_rc = title.clone();
            let shop_rc = shop.clone();
            let oid_rc = oid.clone();
            let hero_rc = hero.clone();
            let id_rc = id.clone();

            grid = grid.child(
                div()
                    .id(SharedString::from(format!("lib-card-{}", i)))
                    .relative()
                    .h(px(282.))
                    .rounded(px(10.))
                    .overflow_hidden()
                    .bg(rgb(0x14141d))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgb(0x1c1c28)))
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.context_menu = Some(ContextMenu::LibraryGame {
                                x: f32::from(ev.position.x),
                                y: f32::from(ev.position.y),
                                game_key: id_rc.clone(),
                                shop: shop_rc.clone(),
                                oid: oid_rc.clone(),
                                title: title_rc.clone(),
                                hero: hero_rc.clone(),
                                is_fav: fav,
                                exe_path: exe_path.clone(),
                            });
                            cx.notify();
                        }),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.context_menu = None;
                        this.open_game(shop.clone(), oid.clone(), title_c.clone(), hero.clone(), cx);
                    }))
                    .when_some(self.img_paths.get(&cover_key), |el, p| {
                        el.child(img(p.clone()).size_full().object_fit(ObjectFit::Cover))
                    })
                    .child(div().absolute().inset_0().bg(linear_gradient(
                        180.,
                        linear_color_stop(rgba(0x00000000), 0.42),
                        linear_color_stop(rgba(0x08080cf5), 1.0),
                    )))
                    .when(ready, |el| {
                        el.child(
                            div()
                                .absolute()
                                .top_2()
                                .left_2()
                                .px_2()
                                .py(px(2.))
                                .rounded(px(4.))
                                .bg(rgba(0x0a0a0cd0))
                                .border_1()
                                .border_color(rgba(0x42d39266))
                                .text_xs()
                                .text_color(rgb(0x42d392))
                                .child("READY"),
                        )
                    })
                    .when(fav, |el| {
                        el.child(
                            div()
                                .absolute()
                                .top_2()
                                .right_2()
                                .px_2()
                                .py(px(2.))
                                .rounded(px(4.))
                                .bg(rgba(0x0a0a0cc8))
                                .text_xs()
                                .text_color(rgb(0xf5b942))
                                .child("★"),
                        )
                    })
                    .child(
                        div()
                            .absolute()
                            .bottom_0()
                            .left_0()
                            .right_0()
                            .p_3()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .gap(px(3.))
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0xffffff))
                                    .overflow_hidden().whitespace_nowrap()
                                    .child(title),
                            )
                            .child(div().text_xs().text_color(rgb(0x9a9da8)).child(pt)),
                    ),
            );
        }

        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .p_6()
            .gap_5()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(fpill("lf-all", format!("All ({})", total_games), LibraryFilter::All))
                            .child(fpill("lf-fav", format!("Favorites ({})", fav_count), LibraryFilter::Favorites))
                            .child(fpill("lf-inst", format!("Installed ({})", inst_count), LibraryFilter::Installed)),
                    )
                    .child(div().w(px(260.)).child(self.library_search.clone())),
            )
            .child(grid)
    }

    fn render_game_details(
        &self,
        shop: &str,
        oid: &str,
        title: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let key = format!("{}:{}", shop, oid);
        let stored = self.store.get(Some("games"), &key);
        let in_lib = stored
            .as_ref()
            .map(|g| !g.get("isDeleted").and_then(|v| v.as_bool()).unwrap_or(false))
            .unwrap_or(false);
        let is_fav = stored
            .as_ref()
            .and_then(|g| g.get("isFavorite"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let has_exe = stored
            .as_ref()
            .and_then(|g| g.get("executablePath"))
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);

        let meta_line = if let Some(info) = &self.detail_info {
            let mut parts = Vec::new();
            if let Some(dev) = info.developers.first() {
                parts.push(dev.clone());
            }
            if !info.release_date.is_empty() {
                parts.push(info.release_date.clone());
            }
            parts.join("  •  ")
        } else {
            String::new()
        };

        let mut genre_pills = div().flex().items_center().flex_wrap().gap_2();
        if let Some(info) = &self.detail_info {
            for g in info.genres.iter().take(5) {
                genre_pills = genre_pills.child(
                    div()
                        .px_2()
                        .py(px(2.))
                        .rounded(px(4.))
                        .bg(rgba(0xffffff18))
                        .border_1()
                        .border_color(rgba(0xffffff20))
                        .text_xs()
                        .text_color(rgb(0xe0e1ea))
                        .child(g.clone()),
                );
            }
        }

        let hero_key = format!("hero:{}", key);
        let shop_s = shop.to_string();
        let oid_s = oid.to_string();
        let title_s = title.to_string();

        let mut root = div().flex().flex_col().w_full().min_w_0().pb_8();

        root = root.child(
            div()
                .relative()
                .w_full()
                .h(px(320.))
                .bg(rgb(0x131318))
                .overflow_hidden()
                .when_some(self.img_paths.get(&hero_key), |el, p| {
                    el.child(img(p.clone()).size_full().object_fit(ObjectFit::Cover))
                })
                .child(div().absolute().inset_0().bg(linear_gradient(
                    180.,
                    linear_color_stop(rgba(0x00000018), 0.15),
                    linear_color_stop(rgba(0x0f0f13ff), 1.0),
                )))
                .child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .px_6()
                        .pb_5()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(genre_pills)
                        .child(
                            div()
                                .text_2xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0xffffff))
                                .child(title.to_string()),
                        )
                        .child(div().text_xs().text_color(rgb(0xb4b6be)).child(meta_line)),
                ),
        );

        root = root.child(
            div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_3()
                .px_6()
                .py_3()
                .bg(rgb(0x131319))
                .child(
                    div()
                        .id("gd-play")
                        .px_5()
                        .py_2()
                        .rounded(px(7.))
                        .bg(if has_exe { rgb(0xf0f1f7) } else { rgb(0x26262e) })
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(if has_exe { rgb(0x0a0a0c) } else { rgb(0x8e919b) })
                        .cursor_pointer()
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(g) = this.store.get(Some("games"), &this.detail_key) {
                                let prefs = this.store.get_preferences();
                                match launcher::launch_game(&g, &prefs) {
                                    Ok(m) => this.toast = Some(m),
                                    Err(e) => this.toast = Some(format!("Launch error: {}", e)),
                                }
                                cx.notify();
                            }
                        }))
                        .child(if has_exe { "▶  Play" } else { "Play (Set Exe)" }),
                )
                .child(
                    div()
                        .id("gd-dl-opts")
                        .px_4()
                        .py_2()
                        .rounded(px(7.))
                        .bg(rgb(0x1f1f27))
                        .border_1()
                        .border_color(rgba(0xffffff1c))
                        .text_sm()
                        .text_color(rgb(0xf0f1f7))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x2b2b36)))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.show_dl_options = !this.show_dl_options;
                            if this.show_dl_options {
                                this.ensure_releases_loaded();
                                if this.releases.is_empty() {
                                    this.sync_sources(cx);
                                }
                            }
                            cx.notify();
                        }))
                        .child(if self.show_dl_options {
                            "Hide Download Options"
                        } else {
                            "↓  Download Options"
                        }),
                )
                .child(
                    div()
                        .id("gd-lib-toggle")
                        .px_4()
                        .py_2()
                        .rounded(px(7.))
                        .bg(rgb(0x1f1f27))
                        .border_1()
                        .border_color(rgba(0xffffff1c))
                        .text_sm()
                        .text_color(rgb(0xf0f1f7))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x2b2b36)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let k = format!("{}:{}", shop_s, oid_s);
                            let exists = this
                                .store
                                .get(Some("games"), &k)
                                .map(|g| !g.get("isDeleted").and_then(|v| v.as_bool()).unwrap_or(false))
                                .unwrap_or(false);
                            if exists {
                                if let Some(mut g) = this.store.get(Some("games"), &k) {
                                    if let Some(o) = g.as_object_mut() {
                                        o.insert("isDeleted".into(), json!(true));
                                    }
                                    this.store.put(Some("games"), &k, g);
                                }
                            } else {
                                let h = this.detail_info.as_ref().and_then(|d| d.hero_url.clone());
                                this.store.put(
                                    Some("games"),
                                    &k,
                                    json!({
                                        "title": title_s,
                                        "shop": shop_s,
                                        "objectId": oid_s,
                                        "playTimeInMilliseconds": 0,
                                        "isDeleted": false,
                                        "isFavorite": false,
                                        "libraryHeroImageUrl": h
                                    }),
                                );
                            }
                            this.persist_store();
                            cx.notify();
                        }))
                        .child(if in_lib { "✓  In Library" } else { "+  Add to Library" }),
                )
                .when(in_lib, |el| {
                    el.child(
                        div()
                            .id("gd-fav")
                            .px_3()
                            .py_2()
                            .rounded(px(7.))
                            .bg(rgb(0x1f1f27))
                            .border_1()
                            .border_color(rgba(0xffffff1c))
                            .text_sm()
                            .text_color(if is_fav { rgb(0xf5b942) } else { rgb(0xb4b6be) })
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                let k = this.detail_key.clone();
                                if let Some(mut g) = this.store.get(Some("games"), &k) {
                                    let cur = g.get("isFavorite").and_then(|v| v.as_bool()).unwrap_or(false);
                                    if let Some(o) = g.as_object_mut() {
                                        o.insert("isFavorite".into(), json!(!cur));
                                    }
                                    this.store.put(Some("games"), &k, g);
                                    this.persist_store();
                                    cx.notify();
                                }
                            }))
                            .child(if is_fav { "★" } else { "☆" }),
                    )
                }),
        );

        let mut body = div().flex().flex_col().w_full().min_w_0().p_6().gap_5();

        if self.show_dl_options {
            let matches = sources::search(&self.releases, title, 25);
            let mut panel = div()
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .gap_2()
                .p_4()
                .rounded(px(10.))
                .bg(rgb(0x15151b))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .pb_2()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0xf0f1f7))
                                .child(format!("Download Options ({})", matches.len())),
                        )
                        .child(
                            div()
                                .id("gd-sync")
                                .px_3()
                                .py_1()
                                .rounded(px(5.))
                                .bg(rgb(0x24242c))
                                .text_xs()
                                .text_color(rgb(0xdadbe1))
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| this.sync_sources(cx)))
                                .child(if self.syncing_sources { "Syncing..." } else { "Sync Sources" }),
                        ),
                );
            if matches.is_empty() {
                panel = panel.child(
                    div()
                        .text_xs()
                        .text_color(rgb(0x848794))
                        .child("No matching releases found in synced sources."),
                );
            } else {
                let cover_hint = self
                .detail_info
                .as_ref()
                .and_then(|d| d.hero_url.clone())
                .or_else(|| {
                    if shop == "steam" && !oid.is_empty() {
                        Some(format!(
                            "https://shared.fastly.steamstatic.com/store_item_assets/steam/apps/{}/header.jpg",
                            oid
                        ))
                    } else {
                        None
                    }
                });
            for (i, r) in matches.into_iter().enumerate() {
                    let uris = r.uris.clone();
                    let is_mag = uris.iter().any(|u| u.starts_with("magnet:") || u.ends_with(".torrent"));
                    let rt = r.title.clone();
                    let rs = r.source_name.clone();
                    let sz = r.file_size.clone().unwrap_or_else(|| "Unknown size".into());
                    let sz_c = sz.clone();
                    let gk = key.clone();
                    let ch = cover_hint.clone();
                    let sub_lbl = if uris.len() > 1 {
                        format!(
                            "{}  •  {}  •  {} links",
                            rs,
                            sz,
                            uris.len()
                        )
                    } else {
                        format!("{}  •  {}  •  {}", rs, sz, if is_mag { "Torrent" } else { "PixelDrain" })
                    };
                    panel = panel.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .px_3()
                            .py_2()
                            .rounded(px(6.))
                            .bg(rgb(0x1d1d24))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .flex_1()
                                    .child(div().text_xs().text_color(rgb(0xf5f5f7)).overflow_hidden().whitespace_nowrap().child(rt.clone()))
                                    .child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x848794))
                                            .child(sub_lbl),
                                    ),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("gd-opt-dl-{}", i)))
                                    .px_3()
                                    .py_1()
                                    .rounded(px(5.))
                                    .bg(rgb(0xf0f1f7))
                                    .text_xs()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(0x0a0a0c))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_download_modal(
                                            Some(gk.clone()),
                                            rt.clone(),
                                            rs.clone(),
                                            sz_c.clone(),
                                            ch.clone(),
                                            uris.clone(),
                                            cx,
                                        );
                                    }))
                                    .child("Download"),
                            ),
                    );
                }
            }
            body = body.child(panel);
        }

        if let Some(info) = &self.detail_info {
            if !info.screenshots.is_empty() {
                let total_shots = info.screenshots.len();
                let full_k = format!("shotfull:{}:{}", key, self.selected_shot);
                let thumb_k = format!("shot:{}:{}", key, self.selected_shot);
                let active_path = self.img_paths.get(&full_k).or_else(|| self.img_paths.get(&thumb_k));

                let prev_i = if self.selected_shot == 0 { total_shots - 1 } else { self.selected_shot - 1 };
                let next_i = (self.selected_shot + 1) % total_shots;
                let prev_u = info.screenshots[prev_i].full_url.clone();
                let next_u = info.screenshots[next_i].full_url.clone();
                let k_prev = key.clone();
                let k_next = key.clone();

                let mut strip = div()
                    .id("shots-strip")
                    .flex()
                    .items_center()
                    .gap_2()
                    .overflow_x_scroll()
                    .w_full();
                for (i, s) in info.screenshots.iter().enumerate() {
                    let tk = format!("shot:{}:{}", key, i);
                    let full_u = s.full_url.clone();
                    let k_cb = key.clone();
                    let sel = i == self.selected_shot;
                    strip = strip.child(
                        div()
                            .id(SharedString::from(format!("shot-thumb-{}", i)))
                            .w(px(140.))
                            .h(px(78.))
                            .flex_shrink_0()
                            .rounded(px(6.))
                            .overflow_hidden()
                            .bg(rgb(0x1c1c22))
                            .border_2()
                            .border_color(if sel { rgb(0xf0f1f7) } else { rgba(0xffffff14) })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected_shot = i;
                                this.request_image(format!("shotfull:{}:{}", k_cb, i), full_u.clone());
                                cx.notify();
                            }))
                            .when_some(self.img_paths.get(&tk), |el, p| {
                                el.child(img(p.clone()).size_full().object_fit(ObjectFit::Cover))
                            }),
                    );
                }

                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .min_w_0()
                        .gap_3()
                        .p_4()
                        .rounded(px(10.))
                        .bg(rgb(0x14141a))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xf5f5f7))
                                        .child("Screenshots"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(0x848794))
                                        .child(format!("{} / {}", self.selected_shot + 1, total_shots)),
                                ),
                        )
                        .child(
                            div()
                                .relative()
                                .w_full()
                                .h(px(360.))
                                .rounded(px(8.))
                                .overflow_hidden()
                                .bg(rgb(0x0b0b0e))
                                .flex()
                                .items_center()
                                .justify_center()
                                .when_some(active_path, |el, p| {
                                    el.child(img(p.clone()).size_full().object_fit(ObjectFit::Contain))
                                })
                                .child(
                                    div()
                                        .id("shot-prev")
                                        .absolute()
                                        .left_3()
                                        .size(px(36.))
                                        .rounded(px(8.))
                                        .bg(rgba(0x0a0a0cc8))
                                        .border_1()
                                        .border_color(rgba(0xffffff24))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_base()
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgba(0xffffff28)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.selected_shot = prev_i;
                                            this.request_image(format!("shotfull:{}:{}", k_prev, prev_i), prev_u.clone());
                                            cx.notify();
                                        }))
                                        .child("‹"),
                                )
                                .child(
                                    div()
                                        .id("shot-next")
                                        .absolute()
                                        .right_3()
                                        .size(px(36.))
                                        .rounded(px(8.))
                                        .bg(rgba(0x0a0a0cc8))
                                        .border_1()
                                        .border_color(rgba(0xffffff24))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .text_base()
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgba(0xffffff28)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.selected_shot = next_i;
                                            this.request_image(format!("shotfull:{}:{}", k_next, next_i), next_u.clone());
                                            cx.notify();
                                        }))
                                        .child("›"),
                                ),
                        )
                        .child(strip),
                );
            }

            let about_body = if !info.about_text.is_empty() {
                info.about_text.clone()
            } else {
                info.short_description.clone()
            };

            if !about_body.is_empty() {
                let devs = info.developers.join(", ");
                let pubs = info.publishers.join(", ");
                let expanded = self.about_expanded;

                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .w_full()
                        .min_w_0()
                        .overflow_hidden()
                        .gap_3()
                        .p_5()
                        .rounded(px(10.))
                        .bg(rgb(0x14141a))
                        .child(
                            div()
                                .id("about-toggle")
                                .flex()
                                .items_center()
                                .justify_between()
                                .w_full()
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.about_expanded = !this.about_expanded;
                                    cx.notify();
                                }))
                                .child(
                                    div()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xf5f5f7))
                                        .child("About This Game"),
                                )
                                .child(
                                    div()
                                        .px_3()
                                        .py(px(4.))
                                        .rounded(px(6.))
                                        .bg(rgb(0x1f1f27))
                                        .border_1()
                                        .border_color(rgba(0xffffff18))
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(0xdadbe1))
                                        .hover(|s| s.bg(rgb(0x2a2a35)))
                                        .child(if expanded { "Hide  ▲" } else { "Show  ▼" }),
                                ),
                        )
                        .when(expanded, |el| {
                            el.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .line_height(px(21.))
                                    .text_sm()
                                    .text_color(rgb(0xc2c4d0))
                                    .child(about_body),
                            )
                            .when(!devs.is_empty() || !pubs.is_empty(), |box_el| {
                                box_el.child(
                                    div()
                                        .pt_3()
                                        .border_t_1()
                                        .border_color(rgba(0xffffff10))
                                        .flex()
                                        .flex_wrap()
                                        .gap_6()
                                        .when(!devs.is_empty(), |r| {
                                            r.child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(2.))
                                                    .child(div().text_xs().text_color(rgb(0x767a85)).child("Developer"))
                                                    .child(div().text_xs().text_color(rgb(0xe8e9f2)).child(devs)),
                                            )
                                        })
                                        .when(!pubs.is_empty(), |r| {
                                            r.child(
                                                div()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(2.))
                                                    .child(div().text_xs().text_color(rgb(0x767a85)).child("Publisher"))
                                                    .child(div().text_xs().text_color(rgb(0xe8e9f2)).child(pubs)),
                                            )
                                        }),
                                )
                            })
                        }),
                );
            }

            if in_lib {
                body = body.child(self.render_launch_card(cx));
            }
        } else {
            if self.detail_loading {
                body = body.child(div().text_sm().text_color(rgb(0x848794)).child("Loading screenshots & details..."));
            }
            if in_lib {
                body = body.child(self.render_launch_card(cx));
            }
        }

        root.child(body)
    }

    fn render_launch_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let cur_proton = self
            .store
            .get(Some("games"), &self.detail_key)
            .and_then(|g| g.get("protonPath").and_then(|v| v.as_str()).map(String::from))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                self.store
                    .get_preferences()
                    .get("defaultProtonPath")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string()
            });

        let mut proton_row = div().flex().items_center().flex_wrap().gap_2();
        #[cfg(target_os = "linux")]
        for (i, pv) in self.protons.iter().enumerate() {
            let active = cur_proton == pv.path;
            let ppath = pv.path.clone();
            let pname = pv.name.clone();
            proton_row = proton_row.child(
                div()
                    .id(SharedString::from(format!("gd-proton-{}", i)))
                    .px_3()
                    .py(px(5.))
                    .rounded(px(6.))
                    .bg(if active { rgb(0xf0f1f7) } else { rgb(0x1e1e27) })
                    .text_xs()
                    .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                    .text_color(if active { rgb(0x0a0a0c) } else { rgb(0xc8cad4) })
                    .cursor_pointer()
                    .hover(|s| if active { s.bg(rgb(0xffffff)) } else { s.bg(rgb(0x282834)) })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let k = this.detail_key.clone();
                        if let Some(mut g) = this.store.get(Some("games"), &k) {
                            if let Some(o) = g.as_object_mut() {
                                o.insert("protonPath".into(), json!(ppath));
                            }
                            this.store.put(Some("games"), &k, g);
                            this.persist_store();
                            this.toast = Some(format!("Proton set to {}", pname));
                            this.toast_ticks = 0;
                            cx.notify();
                        }
                    }))
                    .child(pv.name.clone()),
            );
        }

        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap_3()
            .p_5()
            .rounded(px(10.))
            .bg(rgb(0x14141a))
            .child(
                div()
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(0xf5f5f7))
                    .child("Launch & Proton"),
            )
            .when(!self.protons.is_empty(), |el| {
                el.child(div().text_xs().text_color(rgb(0x8e919b)).child("Proton Version"))
                    .child(proton_row)
            })
            .child(div().text_xs().text_color(rgb(0x8e919b)).child("Executable Path"))
            .child(self.edit_exe.clone())
            .child(
                div()
                    .grid()
                    .grid_cols(2)
                    .gap_4()
                    .w_full()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(div().text_xs().text_color(rgb(0x8e919b)).child("Wine Prefix Override"))
                            .child(self.edit_wine.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(div().text_xs().text_color(rgb(0x8e919b)).child("Launch Options"))
                            .child(self.edit_opts.clone()),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pt_1()
                    .child(
                        div()
                            .id("gd-save-cfg")
                            .px_4()
                            .py_2()
                            .rounded(px(6.))
                            .bg(rgb(0xf0f1f7))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x0a0a0c))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0xffffff)))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let k = this.detail_key.clone();
                                let exe = this.edit_exe.read(cx).value.trim().to_string();
                                let wine = this.edit_wine.read(cx).value.trim().to_string();
                                let opts = this.edit_opts.read(cx).value.trim().to_string();
                                if let Some(mut g) = this.store.get(Some("games"), &k) {
                                    if let Some(o) = g.as_object_mut() {
                                        o.insert("executablePath".into(), if exe.is_empty() { Value::Null } else { json!(exe) });
                                        o.insert("winePrefixPath".into(), if wine.is_empty() { Value::Null } else { json!(wine) });
                                        o.insert("launchOptions".into(), if opts.is_empty() { Value::Null } else { json!(opts) });
                                    }
                                    this.store.put(Some("games"), &k, g);
                                    this.persist_store();
                                    this.toast = Some("Saved game configuration".into());
                                    cx.notify();
                                }
                            }))
                            .child("Save Configuration"),
                    )
                    .child(
                        div()
                            .id("gd-open-dl")
                            .px_3()
                            .py_2()
                            .rounded(px(6.))
                            .bg(rgb(0x212129))
                            .border_1()
                            .border_color(rgba(0xffffff1a))
                            .text_xs()
                            .text_color(rgb(0xf0f1f7))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x2b2b36)))
                            .on_click(cx.listener(|this, _, _, _| {
                                let _ = launcher::open_external(&this.store.get_downloads_path());
                            }))
                            .child("Downloads Folder"),
                    ),
            )
    }

    fn render_profile(&self, uid: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let is_me = uid == self.my_user_id();
        let uid_refresh = uid.to_string();
        let uid_chat = uid.to_string();

        let mut root = div().flex().flex_col().w_full().min_w_0().p_6().gap_5();

        if self.profile_loading && self.profile_data.is_none() {
            return root.child(
                div()
                    .p_5()
                    .rounded(px(10.))
                    .bg(rgb(0x14141a))
                    .border_1()
                    .border_color(rgba(0xffffff12))
                    .text_sm()
                    .text_color(rgb(0x848794))
                    .child("Loading profile..."),
            );
        }

        let Some(p) = &self.profile_data else {
            return root.child(
                div()
                    .p_5()
                    .rounded(px(10.))
                    .bg(rgb(0x14141a))
                    .border_1()
                    .border_color(rgba(0xffffff12))
                    .text_sm()
                    .text_color(rgb(0x848794))
                    .child("Could not load profile."),
            );
        };

        let banner_key = format!("banner:{}", p.id);
        let avatar_key = if is_me && self.img_paths.contains_key("avatar") {
            "avatar".to_string()
        } else if self.img_paths.contains_key(&format!("pavatar:{}", p.id)) {
            format!("pavatar:{}", p.id)
        } else {
            format!("friend:{}", p.id)
        };
        let initial = p
            .display_name
            .chars()
            .next()
            .unwrap_or('U')
            .to_uppercase()
            .to_string();
        let friend_online = if is_me {
            Some(true)
        } else {
            self.friends
                .friends
                .iter()
                .find(|f| f.id == p.id)
                .map(|f| f.is_online)
        };

        let mut badges_row = div().flex().items_center().flex_wrap().gap_2();
        for b in p.badges.iter().take(4) {
            badges_row = badges_row.child(
                div()
                    .px_2()
                    .py(px(2.))
                    .rounded(px(4.))
                    .bg(rgba(0xffffff16))
                    .border_1()
                    .border_color(rgba(0xffffff1e))
                    .text_xs()
                    .text_color(rgb(0xdadbe1))
                    .child(b.clone()),
            );
        }

        let banner = div()
            .relative()
            .w_full()
            .h(px(210.))
            .rounded(px(12.))
            .overflow_hidden()
            .bg(linear_gradient(
                135.,
                linear_color_stop(rgb(0x1b1c26), 0.0),
                linear_color_stop(rgb(0x111118), 1.0),
            ))
            .when_some(self.img_paths.get(&banner_key), |el, bp| {
                el.child(img(bp.clone()).size_full().object_fit(ObjectFit::Cover))
            })
            .child(div().absolute().inset_0().bg(linear_gradient(
                180.,
                linear_color_stop(rgba(0x09090c30), 0.0),
                linear_color_stop(rgba(0x0a0a0ef2), 1.0),
            )))
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .p_6()
                    .flex()
                    .items_end()
                    .justify_between()
                    .gap_4()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_4()
                            .min_w_0()
                            .child(self.render_avatar(&avatar_key, &initial, 84., 8., friend_online))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .min_w_0()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .text_2xl()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(rgb(0xffffff))
                                                    .child(p.display_name.clone()),
                                            )
                                            .when(!p.username.is_empty(), |el| {
                                                el.child(
                                                    div()
                                                        .text_sm()
                                                        .text_color(rgb(0x9a9da8))
                                                        .child(format!("@{}", p.username)),
                                                )
                                            }),
                                    )
                                    .when(!p.created_at.is_empty(), |el| {
                                        el.child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(0x8e919d))
                                                .child(format!("Member since {}", p.created_at)),
                                        )
                                    })
                                    .when(!p.badges.is_empty(), |el| el.child(badges_row)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(!is_me, |el| {
                                el.child(
                                    div()
                                        .id("prof-chat-btn")
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .px_4()
                                        .py_2()
                                        .rounded(px(7.))
                                        .bg(rgb(0xf0f1f7))
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0x0a0a0c))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0xffffff)))
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.open_chat(Some(uid_chat.clone()), cx);
                                        }))
                                        .child(self.render_chat_icon(true))
                                        .child("Message"),
                                )
                            })
                            .child(
                                div()
                                    .id("prof-refresh-btn")
                                    .px_3()
                                    .py_2()
                                    .rounded(px(7.))
                                    .bg(rgba(0x18181fd8))
                                    .border_1()
                                    .border_color(rgba(0xffffff20))
                                    .text_xs()
                                    .text_color(rgb(0xf0f1f7))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(0x272732)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.load_profile(uid_refresh.clone(), cx);
                                    }))
                                    .child("Refresh"),
                            ),
                    ),
            );

        root = root.child(banner);

        let stat_card = |label: &'static str, value: String| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_4()
                .rounded(px(10.))
                .bg(rgb(0x14141a))
                .child(div().text_xs().text_color(rgb(0x848794)).child(label))
                .child(
                    div()
                        .text_xl()
                        .font_weight(FontWeight::BOLD)
                        .text_color(rgb(0xf5f5f7))
                        .child(value),
                )
        };

        let hours = p.total_playtime_secs as f64 / 3600.0;
        root = root.child(
            div()
                .grid()
                .grid_cols(4)
                .gap_3()
                .w_full()
                .child(stat_card("Library Games", p.library_count.to_string()))
                .child(stat_card("Total Playtime", format!("{:.1} hrs", hours)))
                .child(stat_card("Friends", p.friends_count.to_string()))
                .child(stat_card("Karma", p.karma.to_string())),
        );

        if !p.bio.trim().is_empty() {
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .min_w_0()
                    .gap_2()
                    .p_4()
                    .rounded(px(10.))
                    .bg(rgb(0x14141a))
                    .border_1()
                    .border_color(rgba(0xffffff14))
                    .child(div().text_xs().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0x848794)).child("Bio"))
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .whitespace_normal()
                            .line_height(px(20.))
                            .text_sm()
                            .text_color(rgb(0xdadbe1))
                            .child(p.bio.clone()),
                    ),
            );
        }

        if !p.top_genres.is_empty() {
            let mut row = div().flex().items_center().flex_wrap().gap_2();
            for (g, cnt) in &p.top_genres {
                row = row.child(
                    div()
                        .px_3()
                        .py(px(5.))
                        .rounded(px(6.))
                        .bg(rgb(0x16161d))
                        .border_1()
                        .border_color(rgba(0xffffff14))
                        .text_xs()
                        .text_color(rgb(0xdadbe1))
                        .child(format!("{} ({})", g, cnt)),
                );
            }
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf5f5f7)).child("Top Genres"))
                    .child(row),
            );
        }

        if !p.recent_games.is_empty() {
            let mut grid = div().grid().grid_cols(3).gap_4().w_full();
            for (i, g) in p.recent_games.iter().enumerate() {
                let k = format!("pgame:{}:{}", g.shop, g.object_id);
                let shop = g.shop.clone();
                let oid = g.object_id.clone();
                let title = g.title.clone();
                let hero = g.hero_url.clone().or_else(|| g.cover_url.clone());
                let pt = format_playtime_mins(g.play_time_secs / 60);

                grid = grid.child(
                    div()
                        .id(SharedString::from(format!("prof-game-{}", i)))
                        .relative()
                        .h(px(180.))
                        .rounded(px(10.))
                        .overflow_hidden()
                        .bg(rgb(0x15151b))
                        .border_1()
                        .border_color(rgba(0xffffff14))
                        .cursor_pointer()
                        .hover(|s| s.border_color(rgba(0xffffff44)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_game(shop.clone(), oid.clone(), title.clone(), hero.clone(), cx);
                        }))
                        .when_some(self.img_paths.get(&k), |el, imgp| {
                            el.child(img(imgp.clone()).size_full().object_fit(ObjectFit::Cover))
                        })
                        .child(div().absolute().inset_0().bg(linear_gradient(
                            180.,
                            linear_color_stop(rgba(0x00000000), 0.28),
                            linear_color_stop(rgba(0x08080cf2), 1.0),
                        )))
                        .child(
                            div()
                                .absolute()
                                .bottom_0()
                                .left_0()
                                .right_0()
                                .p_3()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .gap(px(2.))
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xffffff))
                                        .overflow_hidden().whitespace_nowrap()
                                        .child(g.title.clone()),
                                )
                                .child(div().text_xs().text_color(rgb(0x9a9da8)).child(pt)),
                        ),
                );
            }
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf5f5f7)).child("Recent Activity"))
                    .child(grid),
            );
        }

        root
    }

    fn render_chat(&self, active_id: Option<&str>, cx: &mut Context<Self>) -> impl IntoElement {
        let my_id = self.my_user_id();

        let mut seen = HashSet::new();
        let mut contacts: Vec<(String, String, String, Option<bool>, u64)> = Vec::new();
        for c in &self.chats {
            if seen.insert(c.friend_id.clone()) {
                let on = self
                    .friends
                    .friends
                    .iter()
                    .find(|f| f.id == c.friend_id)
                    .map(|f| f.is_online);
                let sub = if c.last_message.is_empty() {
                    "Start chatting".to_string()
                } else {
                    c.last_message.clone()
                };
                contacts.push((c.friend_id.clone(), c.display_name.clone(), sub, on, c.unread_count));
            }
        }
        for f in &self.friends.friends {
            if seen.insert(f.id.clone()) {
                let sub = if let Some(ref g) = f.current_game {
                    format!("Playing {}", g)
                } else if f.is_online {
                    "Online".to_string()
                } else {
                    "Offline".to_string()
                };
                contacts.push((f.id.clone(), f.display_name.clone(), sub, Some(f.is_online), 0));
            }
        }

        let mut left_inner = div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .p_2()
            .gap_1();

        if contacts.is_empty() {
            left_inner = left_inner.child(
                div()
                    .p_4()
                    .text_xs()
                    .text_color(rgb(0x848794))
                    .child("No conversations yet."),
            );
        } else {
            for (i, (fid, name, sub, on, unread)) in contacts.iter().enumerate() {
                let sel = active_id == Some(fid.as_str());
                let fk = format!("friend:{}", fid);
                let init = name.chars().next().unwrap_or('U').to_uppercase().to_string();
                let fid_c = fid.clone();

                left_inner = left_inner.child(
                    div()
                        .id(SharedString::from(format!("chat-peer-{}", i)))
                        .flex()
                        .items_center()
                        .w_full()
                        .min_w_0()
                        .gap_3()
                        .p(px(9.))
                        .rounded(px(8.))
                        .bg(if sel { rgb(0x1e1e27) } else { rgba(0x00000000) })
                        .border_1()
                        .border_color(if sel { rgba(0xffffff22) } else { rgba(0x00000000) })
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x181820)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.select_chat_friend(fid_c.clone(), cx);
                        }))
                        .child(self.render_avatar(&fk, &init, 38., 6., *on))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .min_w_0()
                                .flex_1()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_2()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(0xf5f5f7))
                                                .overflow_hidden().whitespace_nowrap()
                                                .child(name.clone()),
                                        )
                                        .when(*unread > 0, |el| {
                                            el.child(
                                                div()
                                                    .px(px(6.))
                                                    .py(px(1.))
                                                    .rounded(px(4.))
                                                    .bg(rgb(0x42d392))
                                                    .text_xs()
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(rgb(0x0a0a0c))
                                                    .child(unread.to_string()),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(rgb(0x848794))
                                        .overflow_hidden().whitespace_nowrap()
                                        .child(sub.clone()),
                                ),
                        ),
                );
            }
        }

        let left_list = div()
            .id("chat-contacts-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .child(left_inner);

        let left_pane = div()
            .flex()
            .flex_col()
            .w(px(270.))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(0x0c0c10))
            .child(
                div()
                    .px_4()
                    .py_3()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x9a9da8))
                            .child(format!("CONVERSATIONS ({})", contacts.len())),
                    ),
            )
            .child(left_list);

        let right_pane = if let Some(fid) = active_id {
            let active_contact = contacts.iter().find(|c| c.0 == fid);
            let peer_name = active_contact
                .map(|c| c.1.clone())
                .unwrap_or_else(|| "Friend".to_string());
            let peer_on = active_contact.and_then(|c| c.3);
            let peer_init = peer_name.chars().next().unwrap_or('U').to_uppercase().to_string();
            let peer_key = format!("friend:{}", fid);
            let fid_prof = fid.to_string();
            let fid_ref = fid.to_string();

            let mut msg_inner = div()
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .p_5()
                .gap_3();

            if self.chat_loading && self.chat_messages.is_empty() {
                msg_inner = msg_inner.child(
                    div()
                        .text_sm()
                        .text_color(rgb(0x848794))
                        .child("Loading messages..."),
                );
            } else if self.chat_messages.is_empty() {
                msg_inner = msg_inner.child(
                    div()
                        .text_sm()
                        .text_color(rgb(0x848794))
                        .child(format!("No messages with {} yet. Say hello!", peer_name)),
                );
            } else {
                for m in &self.chat_messages {
                    let mine = m.sender_id == my_id;
                    let ts = format_chat_time(&m.created_at);
                    let row = div()
                        .flex()
                        .w_full()
                        .min_w_0()
                        .when(mine, |el| el.justify_end())
                        .when(!mine, |el| el.justify_start())
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(4.))
                                .max_w(px(460.))
                                .min_w_0()
                                .overflow_hidden()
                                .px_4()
                                .py(px(10.))
                                .rounded(px(12.))
                                .bg(if mine { rgb(0x282936) } else { rgb(0x16161d) })
                                .child(
                                    div()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .line_height(px(20.))
                                        .text_sm()
                                        .text_color(rgb(0xf4f5fa))
                                        .child(m.body.clone()),
                                )
                                .when(!ts.is_empty(), |el| {
                                    el.child(
                                        div()
                                            .text_xs()
                                            .text_color(rgb(0x7c8090))
                                            .when(mine, |t| t.text_right())
                                            .child(ts),
                                    )
                                }),
                        );
                    msg_inner = msg_inner.child(row);
                }
            }

            let msg_list = div()
                .id("chat-msgs-scroll")
                .track_scroll(&self.chat_scroll)
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .overflow_y_scroll()
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _, cx| {
                            this.handle_chat_wheel(ev, cx);
                        }))
                        .child(msg_inner),
                );

            div()
                .flex()
                .flex_col()
                .flex_1()
                .h_full()
                .min_w_0()
                .min_h_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_5()
                        .py_3()
                        .bg(rgb(0x121218))
                        .child(
                            div()
                                .id("chat-peer-hdr")
                                .flex()
                                .items_center()
                                .gap_3()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_profile(fid_prof.clone(), cx);
                                }))
                                .child(self.render_avatar(&peer_key, &peer_init, 36., 6., peer_on))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(0xf5f5f7))
                                                .child(peer_name),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(if peer_on == Some(true) {
                                                    rgb(0x42d392)
                                                } else {
                                                    rgb(0x848794)
                                                })
                                                .child(if peer_on == Some(true) {
                                                    "Online • Click to view profile"
                                                } else {
                                                    "Click to view profile"
                                                }),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("chat-refresh-btn")
                                .px_3()
                                .py(px(5.))
                                .rounded(px(6.))
                                .bg(rgb(0x1c1c24))
                                .border_1()
                                .border_color(rgba(0xffffff18))
                                .text_xs()
                                .text_color(rgb(0xdadbe1))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x272732)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_chat_friend(fid_ref.clone(), cx);
                                }))
                                .child("Refresh"),
                        ),
                )
                .child(msg_list)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .w_full()
                        .min_w_0()
                        .px_5()
                        .py_3()
                        .bg(rgb(0x101016))
                        .child(div().flex_1().min_w_0().child(self.chat_input.clone()))
                        .child(
                            div()
                                .id("chat-send-btn")
                                .flex_shrink_0()
                                .px_5()
                                .py_2()
                                .rounded(px(7.))
                                .bg(rgb(0xf0f1f7))
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0x0a0a0c))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0xffffff)))
                                .on_click(cx.listener(|this, _, _, cx| this.send_active_chat(cx)))
                                .child(if self.chat_sending { "Sending..." } else { "Send" }),
                        ),
                )
        } else {
            div()
                .flex()
                .flex_1()
                .h_full()
                .items_center()
                .justify_center()
                .text_sm()
                .text_color(rgb(0x848794))
                .child("Select a friend to start chatting.")
        };

        div()
            .flex()
            .flex_row()
            .size_full()
            .min_w_0()
            .min_h_0()
            .child(left_pane)
            .child(right_pane)
    }

    fn render_downloads(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let show_mb = self
            .store
            .get_preferences()
            .get("showDownloadSpeedInMegabytes")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);

        let active_cnt = self
            .downloads
            .iter()
            .filter(|d| d.status == DlStatus::Downloading)
            .count();

        let mut root = div().flex().flex_col().w_full().min_w_0().p_6().gap_5().child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(div().text_xl().font_weight(FontWeight::BOLD).text_color(rgb(0xf5f5f7)).child("Downloads"))
                        .child(
                            div()
                                .text_xs()
                                .text_color(rgb(0x848794))
                                .child(format!(
                                    "{} active  •  {} total  •  Right-click a download for options",
                                    active_cnt,
                                    self.downloads.len()
                                )),
                        ),
                )
                .child(
                    div()
                        .id("dl-open-folder")
                        .px_4()
                        .py_2()
                        .rounded(px(8.))
                        .bg(rgb(0x181822))
                        .text_xs()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(0xf0f1f7))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x252535)))
                        .on_click(cx.listener(|this, _, _, _| {
                            let _ = launcher::open_external(&this.store.get_downloads_path());
                        }))
                        .child("Open Downloads Folder"),
                ),
        );

        if self.downloads.is_empty() {
            root = root.child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .py(px(56.))
                    .rounded(px(12.))
                    .bg(rgb(0x13131b))
                    .child(div().text_base().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xdadbe1)).child("No active downloads"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x848794))
                            .child("Open any game and click 'Download Options' to start downloading."),
                    ),
            );
        } else {
            for d in &self.downloads {
                let pct = match d.total {
                    Some(t) if t > 0 => (d.downloaded as f32 / t as f32).clamp(0.0, 1.0),
                    _ if matches!(d.status, DlStatus::Completed | DlStatus::Extracted(_)) => 1.0,
                    _ => 0.0,
                };
                let speed_txt = if show_mb {
                    format!("{:.2} MB/s", d.speed_bps / 1_048_576.0)
                } else {
                    format!("{:.1} Mbps", (d.speed_bps * 8.0) / 1_000_000.0)
                };
                let (status_badge, status_col, status_bg) = match &d.status {
                    DlStatus::Downloading => (
                        if d.is_torrent {
                            format!("{}  •  {} peers", speed_txt, d.peers)
                        } else {
                            speed_txt
                        },
                        rgb(0x3ed598),
                        rgba(0x3ed5981e),
                    ),
                    DlStatus::Paused => ("Paused".into(), rgb(0xf5b942), rgba(0xf5b94220)),
                    DlStatus::Completed => ("Completed".into(), rgb(0x3ed598), rgba(0x3ed59822)),
                    DlStatus::Extracting => ("Extracting...".into(), rgb(0x7aa2f7), rgba(0x7aa2f722)),
                    DlStatus::Extracted(_) => ("Extracted".into(), rgb(0x3ed598), rgba(0x3ed59822)),
                    DlStatus::Failed(e) => (format!("Error: {}", e), rgb(0xf25767), rgba(0xf2576722)),
                };
                let size_line = match d.total {
                    Some(t) if t > 0 => format!(
                        "{} / {}  ({:.1}%)",
                        format_bytes(d.downloaded),
                        format_bytes(t),
                        pct * 100.0
                    ),
                    _ => format!("{}  ({:.1}%)", format_bytes(d.downloaded), pct * 100.0),
                };

                let id = d.id;
                let d_save = d.save_path.clone();
                let d_dir = d.save_dir.clone();
                let cover_key = format!("dlcover:{}", id);
                let mut acts = div().flex().items_center().gap_2();

                if d.status == DlStatus::Downloading {
                    acts = acts.child(
                        div()
                            .id(SharedString::from(format!("dl-pause-{}", id)))
                            .px_3()
                            .py(px(5.))
                            .rounded(px(6.))
                            .bg(rgb(0x232332))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(0xf0f1f7))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x303044)))
                            .on_click(cx.listener(move |this, _, _, cx| this.pause_download(id, cx)))
                            .child("⏸ Pause"),
                    );
                } else if matches!(d.status, DlStatus::Paused | DlStatus::Failed(_)) {
                    acts = acts.child(
                        div()
                            .id(SharedString::from(format!("dl-resume-{}", id)))
                            .px_3()
                            .py(px(5.))
                            .rounded(px(6.))
                            .bg(rgb(0xf2f3f8))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x0a0a0d))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0xffffff)))
                            .on_click(cx.listener(move |this, _, _, cx| this.resume_download(id, cx)))
                            .child("▶ Resume"),
                    );
                }

                if d.status == DlStatus::Completed && is_archive(&d.save_path) {
                    acts = acts.child(
                        div()
                            .id(SharedString::from(format!("dl-ext-{}", id)))
                            .px_3()
                            .py(px(5.))
                            .rounded(px(6.))
                            .bg(rgb(0xf2f3f8))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(0x0a0a0d))
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(t) = this.downloads.iter_mut().find(|x| x.id == id) {
                                    let p = t.save_path.clone();
                                    t.status = DlStatus::Extracting;
                                    let tx = this.bg_tx.clone();
                                    runtime().spawn(async move {
                                        let r = extract_archive(p).await;
                                        let _ = tx.send(BgEvent::Extracted(id, r));
                                    });
                                }
                                cx.notify();
                            }))
                            .child("Extract"),
                    );
                }

                let open_dir_target = if d_save != d_dir {
                    std::path::Path::new(&d_save)
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| d_dir.clone())
                } else {
                    d_dir.clone()
                };
                acts = acts
                    .child(
                        div()
                            .id(SharedString::from(format!("dl-dir-{}", id)))
                            .px_3()
                            .py(px(5.))
                            .rounded(px(6.))
                            .bg(rgb(0x232332))
                            .text_xs()
                            .text_color(rgb(0xdadbe1))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x303044)))
                            .on_click(cx.listener(move |_, _, _, _| {
                                let _ = launcher::open_external(&open_dir_target);
                            }))
                            .child("Folder"),
                    )
                    .child(
                        div()
                            .id(SharedString::from(format!("dl-del-{}", id)))
                            .px_3()
                            .py(px(5.))
                            .rounded(px(6.))
                            .bg(rgba(0xf2576720))
                            .text_xs()
                            .text_color(rgb(0xf25767))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgba(0xf2576738)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.stop_and_delete_download(id, cx);
                            }))
                            .child("Delete"),
                    );

                let cover_box = div()
                    .relative()
                    .w(px(176.))
                    .h(px(100.))
                    .flex_shrink_0()
                    .rounded(px(9.))
                    .overflow_hidden()
                    .bg(rgb(0x1b1b26))
                    .flex()
                    .items_center()
                    .justify_center()
                    .when_some(self.img_paths.get(&cover_key), |el, p| {
                        el.child(img(p.clone()).size_full().object_fit(ObjectFit::Cover))
                    })
                    .when(!self.img_paths.contains_key(&cover_key), |el| {
                        el.child(
                            div()
                                .text_xl()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0x4b4e5e))
                                .child("↓"),
                        )
                    })
                    .child(
                        div()
                            .absolute()
                            .bottom_2()
                            .left_2()
                            .px_2()
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(rgba(0x09090cd8))
                            .text_xs()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if d.is_torrent { rgb(0x3ed598) } else { rgb(0xe4e5ec) })
                            .child(if d.is_torrent { "TORRENT" } else { "DIRECT" }),
                    );

                let fill_col = match d.status {
                    DlStatus::Paused => rgb(0xf5b942),
                    DlStatus::Failed(_) => rgb(0xf25767),
                    DlStatus::Completed | DlStatus::Extracted(_) => rgb(0x3ed598),
                    _ => rgb(0xf2f3f8),
                };

                root = root.child(
                    div()
                        .id(SharedString::from(format!("dl-card-{}", id)))
                        .flex()
                        .items_center()
                        .gap_4()
                        .w_full()
                        .min_w_0()
                        .p_4()
                        .rounded(px(12.))
                        .bg(rgb(0x14141d))
                        .hover(|s| s.bg(rgb(0x181823)))
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.context_menu = Some(ContextMenu::DownloadItem {
                                    x: f32::from(ev.position.x),
                                    y: f32::from(ev.position.y),
                                    dl_id: id,
                                });
                                cx.notify();
                            }),
                        )
                        .child(cover_box)
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_1()
                                .min_w_0()
                                .gap(px(8.))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_3()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(0xffffff))
                                                .overflow_hidden().whitespace_nowrap()
                                                .child(d.title.clone()),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .px(px(8.))
                                                .py(px(2.))
                                                .rounded(px(5.))
                                                .bg(status_bg)
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(status_col)
                                                .child(status_badge),
                                        ),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .h(px(7.))
                                        .rounded(px(99.))
                                        .bg(rgb(0x232331))
                                        .overflow_hidden()
                                        .child(div().h_full().w(gpui::relative(pct)).bg(fill_col)),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap_3()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .min_w_0()
                                                .gap(px(1.))
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(0xc8cad4))
                                                        .overflow_hidden().whitespace_nowrap()
                                                        .child(format!("{}  •  {}", d.source_name, size_line)),
                                                )
                                                .child(
                                                    div()
                                                        .text_xs()
                                                        .text_color(rgb(0x6e7180))
                                                        .overflow_hidden().whitespace_nowrap()
                                                        .child(d.save_dir.clone()),
                                                ),
                                        )
                                        .child(acts),
                                ),
                        ),
                );
            }
        }

        root
    }

    fn render_friends(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let my_code = self.my_user_id();
        let my_code_copy = my_code.clone();
        let filter_q = self.friend_code_input.read(cx).value.trim().to_lowercase();

        let incoming: Vec<_> = self
            .friends
            .requests
            .iter()
            .filter(|r| r.req_type == "RECEIVED")
            .collect();
        let outgoing: Vec<_> = self
            .friends
            .requests
            .iter()
            .filter(|r| r.req_type == "SENT")
            .collect();

        let mut root = div().flex().flex_col().w_full().min_w_0().p_6().gap_5().child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .child(div().text_xl().font_weight(FontWeight::BOLD).text_color(rgb(0xf5f5f7)).child("Friends"))
                        .child(
                            div().text_xs().text_color(rgb(0x848794)).child(format!(
                                "{} friends  •  {} online  •  {} incoming requests",
                                self.friends.friends.len(),
                                self.friends.online_count,
                                incoming.len()
                            )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("fr-add-toggle")
                                .px_4()
                                .py_2()
                                .rounded(px(8.))
                                .bg(if self.show_add_friend { rgb(0x282838) } else { rgb(0xf2f3f8) })
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(if self.show_add_friend { rgb(0xf5f5f7) } else { rgb(0x0a0a0d) })
                                .cursor_pointer()
                                .hover(|s| if self.show_add_friend { s.bg(rgb(0x323246)) } else { s.bg(rgb(0xffffff)) })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.show_add_friend = !this.show_add_friend;
                                    this.friend_lookup = None;
                                    cx.notify();
                                }))
                                .child(if self.show_add_friend { "Close Add Friend" } else { "+ Add Friend" }),
                        )
                        .child(
                            div()
                                .id("fr-refresh")
                                .px_4()
                                .py_2()
                                .rounded(px(8.))
                                .bg(rgb(0x181822))
                                .text_xs()
                                .text_color(rgb(0xf0f1f7))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x252535)))
                                .on_click(cx.listener(|this, _, _, cx| this.refresh_friends(cx)))
                                .child(if self.loading_friends { "Refreshing..." } else { "Refresh" }),
                        ),
                ),
        );

        if self.show_add_friend {
            let mut add_box = div()
                .flex()
                .flex_col()
                .w_full()
                .min_w_0()
                .gap_3()
                .p_5()
                .rounded(px(12.))
                .bg(rgb(0x14141d))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_sm()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0xf5f5f7))
                                .child("Add Friend by Code or Search"),
                        )
                        .child(
                            div()
                                .id("copy-my-code")
                                .px_3()
                                .py(px(4.))
                                .rounded(px(6.))
                                .bg(rgb(0x1e1e2b))
                                .text_xs()
                                .text_color(rgb(0xc8cad4))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x2b2b3c)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(my_code_copy.clone()));
                                    this.toast = Some(format!("Copied your code: {}", my_code_copy));
                                    this.toast_ticks = 0;
                                    cx.notify();
                                }))
                                .child(format!("Your Code: {}  (Copy)", my_code)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .w_full()
                        .min_w_0()
                        .child(div().flex_1().min_w_0().child(self.friend_code_input.clone()))
                        .child(
                            div()
                                .id("fr-find-btn")
                                .flex_shrink_0()
                                .px_4()
                                .py_2()
                                .rounded(px(7.))
                                .bg(rgb(0x232332))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(0xf0f1f7))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x303044)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let q = this.friend_code_input.read(cx).value.clone();
                                    this.lookup_or_add_friend(q, cx);
                                }))
                                .child(if self.friend_lookup_busy { "Searching..." } else { "Find" }),
                        )
                        .child(
                            div()
                                .id("fr-send-direct-btn")
                                .flex_shrink_0()
                                .px_4()
                                .py_2()
                                .rounded(px(7.))
                                .bg(rgb(0xf2f3f8))
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0x0a0a0d))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0xffffff)))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let q = this.friend_code_input.read(cx).value.clone();
                                    this.send_friend_request_code(q, cx);
                                }))
                                .child("Send Request"),
                        ),
                );

            if let Some(ref found) = self.friend_lookup {
                let fk = format!("friend:{}", found.id);
                let init = found.display_name.chars().next().unwrap_or('U').to_uppercase().to_string();
                let fid_p = found.id.clone();
                let fid_a = found.id.clone();
                add_box = add_box.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .p_3()
                        .rounded(px(9.))
                        .bg(rgb(0x1c1c28))
                        .child(
                            div()
                                .id("fr-found-prof")
                                .flex()
                                .items_center()
                                .gap_3()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_profile(fid_p.clone(), cx);
                                }))
                                .child(self.render_avatar(&fk, &init, 40., 6., None))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(0xffffff))
                                                .child(found.display_name.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(0x8e919d))
                                                .child(format!("Code: {}", found.id)),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id("fr-found-add")
                                .px_4()
                                .py(px(6.))
                                .rounded(px(7.))
                                .bg(rgb(0x3ed598))
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(rgb(0x0a0a0d))
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.send_friend_request_code(fid_a.clone(), cx);
                                }))
                                .child("+ Add Friend"),
                        ),
                );
            }
            root = root.child(add_box);
        }

        if !incoming.is_empty() || !outgoing.is_empty() {
            let mut req_col = div().flex().flex_col().gap_2().w_full();
            if !incoming.is_empty() {
                req_col = req_col.child(
                    div()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0x3ed598))
                        .child(format!("INCOMING FRIEND REQUESTS ({})", incoming.len())),
                );
                for (i, r) in incoming.iter().enumerate() {
                    let fk = format!("friend:{}", r.id);
                    let init = r.display_name.chars().next().unwrap_or('U').to_uppercase().to_string();
                    let rid_p = r.id.clone();
                    let rid_acc = r.id.clone();
                    let rid_dec = r.id.clone();
                    req_col = req_col.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .p_3()
                            .rounded(px(10.))
                            .bg(rgb(0x161a20))
                            .child(
                                div()
                                    .id(SharedString::from(format!("freq-in-prof-{}", i)))
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_profile(rid_p.clone(), cx);
                                    }))
                                    .child(self.render_avatar(&fk, &init, 40., 6., None))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xffffff))
                                                    .child(r.display_name.clone()),
                                            )
                                            .child(div().text_xs().text_color(rgb(0x8e919d)).child("Wants to be your friend")),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("freq-acc-{}", i)))
                                            .px_3()
                                            .py(px(6.))
                                            .rounded(px(6.))
                                            .bg(rgb(0x3ed598))
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0x0a0a0d))
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.respond_friend_req(rid_acc.clone(), true, cx);
                                            }))
                                            .child("✓ Accept"),
                                    )
                                    .child(
                                        div()
                                            .id(SharedString::from(format!("freq-dec-{}", i)))
                                            .px_3()
                                            .py(px(6.))
                                            .rounded(px(6.))
                                            .bg(rgba(0xf2576724))
                                            .text_xs()
                                            .text_color(rgb(0xf25767))
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.respond_friend_req(rid_dec.clone(), false, cx);
                                            }))
                                            .child("✕ Decline"),
                                    ),
                            ),
                    );
                }
            }
            if !outgoing.is_empty() {
                req_col = req_col.child(
                    div()
                        .pt_2()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(0x8e919d))
                        .child(format!("SENT REQUESTS ({})", outgoing.len())),
                );
                for (i, r) in outgoing.iter().enumerate() {
                    let fk = format!("friend:{}", r.id);
                    let init = r.display_name.chars().next().unwrap_or('U').to_uppercase().to_string();
                    let rid_p = r.id.clone();
                    let rid_can = r.id.clone();
                    req_col = req_col.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .p_3()
                            .rounded(px(10.))
                            .bg(rgb(0x14141d))
                            .child(
                                div()
                                    .id(SharedString::from(format!("freq-out-prof-{}", i)))
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.open_profile(rid_p.clone(), cx);
                                    }))
                                    .child(self.render_avatar(&fk, &init, 38., 6., None))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(0xf5f5f7))
                                                    .child(r.display_name.clone()),
                                            )
                                            .child(div().text_xs().text_color(rgb(0x7c8090)).child("Pending")),
                                    ),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("freq-can-{}", i)))
                                    .px_3()
                                    .py(px(5.))
                                    .rounded(px(6.))
                                    .bg(rgb(0x232332))
                                    .text_xs()
                                    .text_color(rgb(0xc8cad4))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(0x303044)))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.cancel_friend_req(rid_can.clone(), cx);
                                    }))
                                    .child("Cancel"),
                            ),
                    );
                }
            }
            root = root.child(req_col);
        }

        let visible_friends: Vec<&FriendItem> = self
            .friends
            .friends
            .iter()
            .filter(|f| {
                !self.show_add_friend
                    || filter_q.is_empty()
                    || f.display_name.to_lowercase().contains(&filter_q)
                    || f.id.to_lowercase().contains(&filter_q)
            })
            .collect();

        if visible_friends.is_empty() {
            root = root.child(
                div()
                    .p_5()
                    .rounded(px(10.))
                    .bg(rgb(0x14141d))
                    .text_sm()
                    .text_color(rgb(0x848794))
                    .child(if self.loading_friends { "Loading friends..." } else { "No friends found." }),
            );
        } else {
            let mut grid = div().grid().grid_cols(2).gap_3().w_full();
            for (i, f) in visible_friends.iter().enumerate() {
                let fk = format!("friend:{}", f.id);
                let init = f
                    .display_name
                    .chars()
                    .next()
                    .unwrap_or('U')
                    .to_uppercase()
                    .to_string();
                let status = if let Some(ref g) = f.current_game {
                    format!("Playing {}", g)
                } else if f.is_online {
                    "Online".into()
                } else {
                    "Offline".into()
                };
                let fid_prof = f.id.clone();
                let fid_chat = f.id.clone();

                grid = grid.child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .p_3()
                        .rounded(px(10.))
                        .bg(rgb(0x14141d))
                        .hover(|s| s.bg(rgb(0x1b1b27)))
                        .child(
                            div()
                                .id(SharedString::from(format!("fr-prof-{}", i)))
                                .flex()
                                .items_center()
                                .gap_3()
                                .flex_1()
                                .min_w_0()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_profile(fid_prof.clone(), cx);
                                }))
                                .child(self.render_avatar(&fk, &init, 44., 6., Some(f.is_online)))
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .text_sm()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(0xf5f5f7))
                                                .overflow_hidden().whitespace_nowrap()
                                                .child(f.display_name.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(if f.is_online { rgb(0x3ed598) } else { rgb(0x848794) })
                                                .overflow_hidden().whitespace_nowrap()
                                                .child(status),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .id(SharedString::from(format!("fr-chat-{}", i)))
                                .flex()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py(px(6.))
                                .rounded(px(6.))
                                .bg(rgb(0x20202c))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(0xf0f1f7))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x2d2d3d)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.open_chat(Some(fid_chat.clone()), cx);
                                }))
                                .child(self.render_chat_icon(false))
                                .child("Chat"),
                        ),
                );
            }
            root = root.child(grid);
        }

        root
    }

    fn render_settings(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let prefs = self.store.get_preferences();
        let gamemode = prefs.get("autoRunGamemode").and_then(|v| v.as_bool()).unwrap_or(false);
        let show_mb = prefs
            .get("showDownloadSpeedInMegabytes")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let srcs = self.store.values(Some("downloadSources"));

        let stab = |id: &'static str, lbl: String, t: SettingsTab| {
            let active = self.settings_tab == t;
            div()
                .id(id)
                .px_4()
                .py_2()
                .rounded(px(7.))
                .border_1()
                .border_color(if active { rgb(0xf0f1f7) } else { rgba(0xffffff16) })
                .bg(if active { rgb(0xf0f1f7) } else { rgb(0x16161b) })
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(if active { rgb(0x0a0a0c) } else { rgb(0xc8cad4) })
                .cursor_pointer()
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings_tab = t;
                    cx.notify();
                }))
                .child(lbl)
        };

        let mut root = div().flex().flex_col().w_full().min_w_0().p_6().gap_5().child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(stab("st-gen", "General".into(), SettingsTab::General))
                .child(stab(
                    "st-src",
                    format!("Download Sources ({})", srcs.len()),
                    SettingsTab::Sources,
                )),
        );

        match self.settings_tab {
            SettingsTab::General => {
                let my_id = self.my_user_id();
                let signed_in = !my_id.is_empty();
                let user_obj = self.store.get(None, "user");
                let acc_name = user_obj
                    .as_ref()
                    .and_then(|u| u.get("displayName").and_then(|v| v.as_str()).map(String::from))
                    .unwrap_or_else(|| "Guest".to_string());
                let acc_init = acc_name
                    .chars()
                    .next()
                    .unwrap_or('G')
                    .to_uppercase()
                    .to_string();
                let my_id_acc = my_id.clone();

                root = root
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_4()
                            .p_5()
                            .rounded(px(10.))
                            .bg(rgb(0x14141a))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .child(self.render_avatar("avatar", &acc_init, 42., 7., Some(signed_in)))
                                    .child(
                                        div()
                                            .flex()
                                            .flex_col()
                                            .gap(px(2.))
                                            .child(
                                                div()
                                                    .text_sm()
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .text_color(rgb(0xf5f5f7))
                                                    .child(if signed_in {
                                                        format!("Hydra Account  •  {}", acc_name)
                                                    } else {
                                                        "Hydra Account  •  Not signed in".to_string()
                                                    }),
                                            )
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_color(rgb(0x848794))
                                                    .child(if signed_in {
                                                        format!("ID: {}  •  Cloud library, friends & chat active", my_id)
                                                    } else {
                                                        "Sign in via browser or token to sync library, friends, and chat".to_string()
                                                    }),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .when(signed_in, |el| {
                                        el.child(
                                            div()
                                                .id("set-view-prof")
                                                .px_3()
                                                .py_2()
                                                .rounded(px(7.))
                                                .bg(rgb(0x212128))
                                                .border_1()
                                                .border_color(rgba(0xffffff1c))
                                                .text_xs()
                                                .text_color(rgb(0xf0f1f7))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(rgb(0x2c2c37)))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.open_profile(my_id_acc.clone(), cx);
                                                }))
                                                .child("View Profile"),
                                        )
                                        .child(
                                            div()
                                                .id("set-signout")
                                                .px_3()
                                                .py_2()
                                                .rounded(px(7.))
                                                .bg(rgba(0xf257671f))
                                                .border_1()
                                                .border_color(rgba(0xf2576760))
                                                .text_xs()
                                                .text_color(rgb(0xf25767))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(rgba(0xf2576734)))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.sign_out(cx);
                                                }))
                                                .child("Sign Out"),
                                        )
                                    })
                                    .when(!signed_in, |el| {
                                        el.child(
                                            div()
                                                .id("set-signin")
                                                .px_4()
                                                .py_2()
                                                .rounded(px(7.))
                                                .bg(rgb(0xfacc15))
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(0x0a0a0c))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(rgb(0xfde047)))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.show_auth_modal = true;
                                                    this.auth_status = None;
                                                    cx.notify();
                                                }))
                                                .child("Sign in with Hydra"),
                                        )
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .p_5()
                            .rounded(px(10.))
                            .bg(rgb(0x14141a))
                            .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf5f5f7)).child("Downloads & Compatibility"))
                            .child(div().text_xs().text_color(rgb(0x8e919b)).child("Downloads Directory"))
                            .child(self.pref_dl_path.clone())
                            .child(div().text_xs().text_color(rgb(0x8e919b)).child("Default Proton Path"))
                            .child(self.pref_proton.clone())
                            .child(div().text_xs().text_color(rgb(0x8e919b)).child("Default Wine Prefix Path"))
                            .child(self.pref_wine.clone())
                            .child(div().text_xs().text_color(rgb(0x8e919b)).child("Torrent Network Interface"))
                            .child(self.pref_net.clone())
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_3()
                                    .pt_1()
                                    .child(
                                        div()
                                            .id("tog-gm")
                                            .px_3()
                                            .py(px(6.))
                                            .rounded(px(6.))
                                            .bg(if gamemode { rgba(0x42d39224) } else { rgb(0x212128) })
                                            .border_1()
                                            .border_color(if gamemode { rgb(0x42d392) } else { rgba(0xffffff1a) })
                                            .text_xs()
                                            .text_color(if gamemode { rgb(0x42d392) } else { rgb(0xb4b6be) })
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let mut p = this.store.get_preferences();
                                                let cur = p.get("autoRunGamemode").and_then(|v| v.as_bool()).unwrap_or(false);
                                                if let Some(o) = p.as_object_mut() {
                                                    o.insert("autoRunGamemode".into(), json!(!cur));
                                                }
                                                this.store.put(None, "userPreferences", p);
                                                this.persist_store();
                                                cx.notify();
                                            }))
                                            .child(if gamemode { "✓ Auto-run GameMode" } else { "Auto-run GameMode: Off" }),
                                    )
                                    .child(
                                        div()
                                            .id("tog-mb")
                                            .px_3()
                                            .py(px(6.))
                                            .rounded(px(6.))
                                            .bg(if show_mb { rgba(0x42d39224) } else { rgb(0x212128) })
                                            .border_1()
                                            .border_color(if show_mb { rgb(0x42d392) } else { rgba(0xffffff1a) })
                                            .text_xs()
                                            .text_color(if show_mb { rgb(0x42d392) } else { rgb(0xb4b6be) })
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                let mut p = this.store.get_preferences();
                                                let cur = p.get("showDownloadSpeedInMegabytes").and_then(|v| v.as_bool()).unwrap_or(true);
                                                if let Some(o) = p.as_object_mut() {
                                                    o.insert("showDownloadSpeedInMegabytes".into(), json!(!cur));
                                                }
                                                this.store.put(None, "userPreferences", p);
                                                this.persist_store();
                                                cx.notify();
                                            }))
                                            .child(if show_mb { "✓ Show Speed in MB/s" } else { "Speed in Mbps" }),
                                    ),
                            )
                            .child(
                                div().pt_2().child(
                                    div()
                                        .id("save-prefs")
                                        .w(px(140.))
                                        .py_2()
                                        .rounded(px(7.))
                                        .bg(rgb(0xf0f1f7))
                                        .text_center()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0x0a0a0c))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0xffffff)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let dl = this.pref_dl_path.read(cx).value.trim().to_string();
                                            let pr = this.pref_proton.read(cx).value.trim().to_string();
                                            let wp = this.pref_wine.read(cx).value.trim().to_string();
                                            let ni = this.pref_net.read(cx).value.trim().to_string();
                                            let mut p = this.store.get_preferences();
                                            if let Some(o) = p.as_object_mut() {
                                                o.insert("downloadsPath".into(), json!(dl));
                                                o.insert("defaultProtonPath".into(), json!(pr));
                                                o.insert("defaultWinePrefixPath".into(), json!(wp));
                                                o.insert("torrentNetworkInterface".into(), json!(ni));
                                            }
                                            this.store.put(None, "userPreferences", p);
                                            this.persist_store();
                                            this.toast = Some("Settings saved".into());
                                            cx.notify();
                                        }))
                                        .child("Save Settings"),
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .p_5()
                            .rounded(px(10.))
                            .bg(rgb(0x14141a))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf5f5f7)).child("Hydra DB Sync"))
                                    .child(
                                        div().text_xs().text_color(rgb(0x848794)).child(format!(
                                            "{} library games  •  {} download sources  •  All preferences synced",
                                            self.library_cache.len(),
                                            srcs.len()
                                        )),
                                    ),
                            )
                            .child(
                                div()
                                    .id("remigrate-btn")
                                    .px_4()
                                    .py_2()
                                    .rounded(px(7.))
                                    .bg(rgb(0x212128))
                                    .border_1()
                                    .border_color(rgba(0xffffff1c))
                                    .text_xs()
                                    .text_color(rgb(0xf0f1f7))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(rgb(0x2c2c37)))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.toast = Some("Re-syncing from Hydra DB...".into());
                                        let tx = this.bg_tx.clone();
                                        runtime().spawn(async move {
                                            let res = StoreData::migrate_from_hydra().map_err(|e| format!("{:#}", e));
                                            let _ = tx.send(BgEvent::Remigrated(res));
                                        });
                                        cx.notify();
                                    }))
                                    .child("Re-sync from Hydra DB"),
                            ),
                    );
            }
            SettingsTab::Sources => {
                root = root.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .p_4()
                        .rounded(px(10.))
                        .bg(rgb(0x14141a))
                        .border_1()
                        .border_color(rgba(0xffffff14))
                        .child(div().text_sm().font_weight(FontWeight::SEMIBOLD).text_color(rgb(0xf5f5f7)).child("Add Download Source"))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(div().w(px(180.)).flex_shrink_0().child(self.new_src_name.clone()))
                                .child(div().flex_1().min_w_0().child(self.new_src_url.clone()))
                                .child(
                                    div()
                                        .id("add-src-btn")
                                        .px_4()
                                        .py_2()
                                        .rounded(px(6.))
                                        .bg(rgb(0xf0f1f7))
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0x0a0a0c))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let url = this.new_src_url.read(cx).value.trim().to_string();
                                            if url.is_empty() {
                                                return;
                                            }
                                            let name_in = this.new_src_name.read(cx).value.trim().to_string();
                                            let name = if name_in.is_empty() {
                                                url.split('/').last().unwrap_or("Source").to_string()
                                            } else {
                                                name_in
                                            };
                                            let id = uuid::Uuid::new_v4().to_string()[..8].to_string();
                                            this.store.put(
                                                Some("downloadSources"),
                                                &id,
                                                json!({ "id": id, "name": name, "url": url, "status": "MATCHED", "downloadCount": 0 }),
                                            );
                                            this.new_src_name.update(cx, |f, cx| f.set_value(String::new(), cx));
                                            this.new_src_url.update(cx, |f, cx| f.set_value(String::new(), cx));
                                            this.persist_store();
                                            this.toast = Some("Added source".into());
                                            cx.notify();
                                        }))
                                        .child("Add"),
                                ),
                        ),
                );
                for (i, s) in srcs.into_iter().enumerate() {
                    let id = s.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let name = s.get("name").and_then(|v| v.as_str()).unwrap_or("Source").to_string();
                    let url = s.get("url").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    root = root.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_3()
                            .px_4()
                            .py_3()
                            .rounded(px(8.))
                            .bg(rgb(0x14141a))
                            .border_1()
                            .border_color(rgba(0xffffff12))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .min_w_0()
                                    .flex_1()
                                    .child(div().text_sm().text_color(rgb(0xf5f5f7)).child(name))
                                    .child(div().text_xs().text_color(rgb(0x848794)).overflow_hidden().whitespace_nowrap().child(url)),
                            )
                            .child(
                                div()
                                    .id(SharedString::from(format!("rm-src-{}", i)))
                                    .px_3()
                                    .py_1()
                                    .rounded(px(5.))
                                    .bg(rgba(0xf2576724))
                                    .text_xs()
                                    .text_color(rgb(0xf25767))
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.store.del(Some("downloadSources"), &id);
                                        this.persist_store();
                                        cx.notify();
                                    }))
                                    .child("Remove"),
                            ),
                    );
                }
            }
        }

        root
    }
    fn render_download_modal(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let modal = self.dl_modal.as_ref()?;
        let cur_uri = modal
            .uris
            .get(modal.selected_uri)
            .or_else(|| modal.uris.first())
            .cloned()
            .unwrap_or_default();
        let is_mag = cur_uri.starts_with("magnet:") || cur_uri.ends_with(".torrent");
        let cur_uri_open = cur_uri.clone();

        let mut mirror_row = div().flex().items_center().flex_wrap().gap_2();
        for (i, u) in modal.uris.iter().enumerate() {
            let active = i == modal.selected_uri;
            let lbl = hoster_label(u);
            mirror_row = mirror_row.child(
                div()
                    .id(SharedString::from(format!("dlm-uri-{}", i)))
                    .px_3()
                    .py(px(5.))
                    .rounded(px(6.))
                    .bg(if active { rgb(0xf0f1f7) } else { rgb(0x1d1d26) })
                    .text_xs()
                    .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                    .text_color(if active { rgb(0x0a0a0c) } else { rgb(0xc8cad4) })
                    .cursor_pointer()
                    .hover(|s| if active { s.bg(rgb(0xffffff)) } else { s.bg(rgb(0x282834)) })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(ref mut m) = this.dl_modal {
                            m.selected_uri = i;
                        }
                        cx.notify();
                    }))
                    .child(lbl),
            );
        }

        let mut proton_row = div().flex().items_center().flex_wrap().gap_2();
        #[cfg(target_os = "linux")]
        for (i, pv) in self.protons.iter().enumerate() {
            let active = modal.selected_proton == pv.path;
            let ppath = pv.path.clone();
            proton_row = proton_row.child(
                div()
                    .id(SharedString::from(format!("dlm-proton-{}", i)))
                    .px_3()
                    .py(px(5.))
                    .rounded(px(6.))
                    .bg(if active { rgb(0xf0f1f7) } else { rgb(0x1d1d26) })
                    .text_xs()
                    .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                    .text_color(if active { rgb(0x0a0a0c) } else { rgb(0xc8cad4) })
                    .cursor_pointer()
                    .hover(|s| if active { s.bg(rgb(0xffffff)) } else { s.bg(rgb(0x282834)) })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(ref mut m) = this.dl_modal {
                            m.selected_proton = ppath.clone();
                        }
                        cx.notify();
                    }))
                    .child(pv.name.clone()),
            );
        }

        Some(
            div()
                .id("dl-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x000000b8))
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .w(px(560.))
                        .max_w_full()
                        .gap_4()
                        .p_6()
                        .rounded(px(12.))
                        .bg(rgb(0x14141c))
                        .shadow_lg()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_3()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .min_w_0()
                                        .flex_1()
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(rgb(0xffffff))
                                                .overflow_hidden().whitespace_nowrap()
                                                .child(modal.title.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(0x8e919d))
                                                .child(format!("{}  •  {}", modal.source_name, modal.file_size)),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("dlm-close")
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(28.))
                                        .rounded(px(6.))
                                        .bg(rgb(0x1f1f29))
                                        .text_xs()
                                        .text_color(rgb(0xc8cad4))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0x2c2c3a)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.dl_modal = None;
                                            cx.notify();
                                        }))
                                        .child("✕"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0x9a9da8))
                                        .child(format!("Mirror / Link ({})", modal.uris.len())),
                                )
                                .child(mirror_row),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0x9a9da8))
                                        .child("Download Location"),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .w_full()
                                        .min_w_0()
                                        .child(div().flex_1().min_w_0().child(self.dl_folder_input.clone()))
                                        .child(
                                            div()
                                                .id("dlm-browse")
                                                .flex_shrink_0()
                                                .px_3()
                                                .py_2()
                                                .rounded(px(7.))
                                                .bg(rgb(0x22222d))
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(0xf0f1f7))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(rgb(0x2e2e3d)))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    let cur = this.dl_folder_input.read(cx).value.clone();
                                                    let tx = this.bg_tx.clone();
                                                    runtime().spawn_blocking(move || {
                                                        let picked = launcher::pick_folder(&cur);
                                                        let _ = tx.send(BgEvent::FolderPicked(picked));
                                                    });
                                                }))
                                                .child("Browse..."),
                                        ),
                                ),
                        )
                        .when(!self.protons.is_empty(), |el| {
                            el.child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(0x9a9da8))
                                            .child("Proton Version (Linux)"),
                                    )
                                    .child(proton_row),
                            )
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .pt_2()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .when(!is_mag && !cur_uri_open.is_empty(), |el| {
                                            el.child(
                                                div()
                                                    .id("dlm-open-browser")
                                                    .px_3()
                                                    .py_2()
                                                    .rounded(px(7.))
                                                    .bg(rgb(0x20202b))
                                                    .text_xs()
                                                    .text_color(rgb(0xdadbe1))
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(rgb(0x2c2c3a)))
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        let _ = launcher::open_external(&cur_uri_open);
                                                        this.dl_modal = None;
                                                        cx.notify();
                                                    }))
                                                    .child("Open in Browser"),
                                            )
                                        }),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .id("dlm-cancel")
                                                .px_4()
                                                .py_2()
                                                .rounded(px(7.))
                                                .bg(rgb(0x20202b))
                                                .text_xs()
                                                .text_color(rgb(0xdadbe1))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(rgb(0x2c2c3a)))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.dl_modal = None;
                                                    cx.notify();
                                                }))
                                                .child("Cancel"),
                                        )
                                        .child(
                                            div()
                                                .id("dlm-start")
                                                .px_5()
                                                .py_2()
                                                .rounded(px(7.))
                                                .bg(rgb(0xf0f1f7))
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(0x0a0a0c))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(rgb(0xffffff)))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.confirm_download_modal(cx);
                                                }))
                                                .child("Start Download"),
                                        ),
                                ),
                        ),
                ),
        )
    }
    fn render_context_menu(&self, window: &Window, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let menu = self.context_menu.as_ref()?;
        let vp = window.viewport_size();
        let max_x = (f32::from(vp.width) - 246.0).max(12.0);
        let max_y = (f32::from(vp.height) - 220.0).max(12.0);
        let (x, y) = match menu {
            ContextMenu::LibraryGame { x, y, .. } | ContextMenu::DownloadItem { x, y, .. } => {
                (x.clamp(12.0, max_x), y.clamp(12.0, max_y))
            }
        };

        let mut items = div()
            .flex()
            .flex_col()
            .w(px(230.))
            .p(px(6.))
            .gap(px(2.))
            .rounded(px(10.))
            .bg(rgb(0x181824))
            .shadow_lg();

        match menu.clone() {
            ContextMenu::LibraryGame {
                game_key,
                shop,
                oid,
                title,
                hero,
                is_fav,
                exe_path,
                ..
            } => {
                let t_open = title.clone();
                let s_open = shop.clone();
                let o_open = oid.clone();
                let h_open = hero.clone();
                items = items.child(
                    div()
                        .id("cm-lib-open")
                        .px_3()
                        .py(px(7.))
                        .rounded(px(6.))
                        .text_xs()
                        .text_color(rgb(0xf0f1f7))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x262638)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.context_menu = None;
                            this.open_game(s_open.clone(), o_open.clone(), t_open.clone(), h_open.clone(), cx);
                        }))
                        .child("Open Game Details"),
                );

                if exe_path.is_some() {
                    let k_play = game_key.clone();
                    items = items.child(
                        div()
                            .id("cm-lib-play")
                            .px_3()
                            .py(px(7.))
                            .rounded(px(6.))
                            .text_xs()
                            .text_color(rgb(0x3ed598))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgb(0x262638)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                if let Some(g) = this.store.get(Some("games"), &k_play) {
                                    let prefs = this.store.get_preferences();
                                    match launcher::launch_game(&g, &prefs) {
                                        Ok(m) => this.toast = Some(m),
                                        Err(e) => this.toast = Some(format!("Launch error: {}", e)),
                                    }
                                    this.toast_ticks = 0;
                                    cx.notify();
                                }
                            }))
                            .child("▶  Play Game"),
                    );
                }

                let k_fav = game_key.clone();
                items = items.child(
                    div()
                        .id("cm-lib-fav")
                        .px_3()
                        .py(px(7.))
                        .rounded(px(6.))
                        .text_xs()
                        .text_color(rgb(0xe4e5ec))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x262638)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.context_menu = None;
                            if let Some(mut g) = this.store.get(Some("games"), &k_fav) {
                                if let Some(o) = g.as_object_mut() {
                                    o.insert("isFavorite".into(), json!(!is_fav));
                                }
                                this.store.put(Some("games"), &k_fav, g);
                                this.persist_store();
                                cx.notify();
                            }
                        }))
                        .child(if is_fav { "☆  Remove Favorite" } else { "★  Add to Favorites" }),
                );

                let k_rm = game_key.clone();
                items = items.child(
                    div()
                        .id("cm-lib-rm")
                        .px_3()
                        .py(px(7.))
                        .rounded(px(6.))
                        .text_xs()
                        .text_color(rgb(0xf5b942))
                        .cursor_pointer()
                        .hover(|s| s.bg(rgb(0x262638)))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.context_menu = None;
                            this.remove_from_library(&k_rm, cx);
                        }))
                        .child("✕  Remove from Library"),
                );

                if let Some(ref exe) = exe_path {
                    let folder = std::path::Path::new(exe)
                        .parent()
                        .map(|p| p.display().to_string())
                        .unwrap_or_else(|| exe.clone());
                    let k_del = game_key.clone();
                    let t_del = title.clone();
                    items = items.child(
                        div()
                            .id("cm-lib-del-files")
                            .px_3()
                            .py(px(7.))
                            .rounded(px(6.))
                            .text_xs()
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(0xf25767))
                            .cursor_pointer()
                            .hover(|s| s.bg(rgba(0xf2576724)))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.context_menu = None;
                                this.delete_confirm = Some(DeleteFilesConfirm {
                                    game_key: k_del.clone(),
                                    title: t_del.clone(),
                                    folder_path: folder.clone(),
                                });
                                cx.notify();
                            }))
                            .child("✕  Delete Game Files from Disk"),
                    );
                }
            }
            ContextMenu::DownloadItem { dl_id, .. } => {
                let dl = self.downloads.iter().find(|d| d.id == dl_id).cloned();
                if let Some(d) = dl {
                    if d.status == DlStatus::Downloading {
                        items = items.child(
                            div()
                                .id("cm-dl-pause")
                                .px_3()
                                .py(px(7.))
                                .rounded(px(6.))
                                .text_xs()
                                .text_color(rgb(0xf5b942))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x262638)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.context_menu = None;
                                    this.pause_download(dl_id, cx);
                                }))
                                .child("⏸  Pause Download"),
                        );
                    } else if matches!(d.status, DlStatus::Paused | DlStatus::Failed(_)) {
                        items = items.child(
                            div()
                                .id("cm-dl-resume")
                                .px_3()
                                .py(px(7.))
                                .rounded(px(6.))
                                .text_xs()
                                .text_color(rgb(0x3ed598))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x262638)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.context_menu = None;
                                    this.resume_download(dl_id, cx);
                                }))
                                .child("▶  Resume Download"),
                        );
                    }

                    let dir = d.save_dir.clone();
                    items = items
                        .child(
                            div()
                                .id("cm-dl-folder")
                                .px_3()
                                .py(px(7.))
                                .rounded(px(6.))
                                .text_xs()
                                .text_color(rgb(0xe4e5ec))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x262638)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.context_menu = None;
                                    let _ = launcher::open_external(&dir);
                                    cx.notify();
                                }))
                                .child("Open Download Folder"),
                        )
                        .child(
                            div()
                                .id("cm-dl-keep")
                                .px_3()
                                .py(px(7.))
                                .rounded(px(6.))
                                .text_xs()
                                .text_color(rgb(0xc8cad4))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(0x262638)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.context_menu = None;
                                    this.remove_download_keep_files(dl_id, cx);
                                }))
                                .child("Remove from List (Keep Files)"),
                        )
                        .child(
                            div()
                                .id("cm-dl-stop-del")
                                .px_3()
                                .py(px(7.))
                                .rounded(px(6.))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(0xf25767))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgba(0xf2576724)))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.context_menu = None;
                                    this.stop_and_delete_download(dl_id, cx);
                                }))
                                .child("✕  Stop & Delete All Files"),
                        );
                }
            }
        }

        Some(
            div()
                .id("cm-backdrop")
                .absolute()
                .inset_0()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.context_menu = None;
                        cx.notify();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _, _, cx| {
                        this.context_menu = None;
                        cx.notify();
                    }),
                )
                .child(
                    div()
                        .absolute()
                        .left(px(x))
                        .top(px(y))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .child(items),
                ),
        )
    }

    fn render_delete_confirm(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let dc = self.delete_confirm.clone()?;
        let dc_ok = dc.clone();
        Some(
            div()
                .id("del-confirm-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x000000b8))
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .w(px(460.))
                        .gap_4()
                        .p_6()
                        .rounded(px(12.))
                        .bg(rgb(0x161620))
                        .shadow_lg()
                        .child(
                            div()
                                .text_base()
                                .font_weight(FontWeight::BOLD)
                                .text_color(rgb(0xffffff))
                                .child(format!("Delete files for {}?", dc.title)),
                        )
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .line_height(px(20.))
                                .text_xs()
                                .text_color(rgb(0xa4a7b5))
                                .child(format!("This will permanently delete:\n{}", dc.folder_path)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_end()
                                .gap_2()
                                .child(
                                    div()
                                        .id("del-cancel")
                                        .px_4()
                                        .py_2()
                                        .rounded(px(7.))
                                        .bg(rgb(0x242432))
                                        .text_xs()
                                        .text_color(rgb(0xe4e5ec))
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.delete_confirm = None;
                                            cx.notify();
                                        }))
                                        .child("Cancel"),
                                )
                                .child(
                                    div()
                                        .id("del-confirm")
                                        .px_4()
                                        .py_2()
                                        .rounded(px(7.))
                                        .bg(rgb(0xf25767))
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xffffff))
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.delete_confirm = None;
                                            this.delete_game_files(dc_ok.clone(), cx);
                                        }))
                                        .child("Delete Permanently"),
                                ),
                        ),
                ),
        )
    }
    fn render_auth_modal(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        if !self.show_auth_modal {
            return None;
        }
        Some(
            div()
                .id("auth-modal-backdrop")
                .absolute()
                .inset_0()
                .bg(rgba(0x000000b8))
                .flex()
                .items_center()
                .justify_center()
                .p_6()
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .w(px(540.))
                        .gap_4()
                        .p_6()
                        .rounded(px(12.))
                        .bg(rgb(0x161620))
                        .shadow_lg()
                        .border_1()
                        .border_color(rgba(0xffffff18))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .child(
                                            div()
                                                .text_base()
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(rgb(0xffffff))
                                                .child("Sign in to Hydra"),
                                        )
                                        .child(
                                            div()
                                                .text_xs()
                                                .text_color(rgb(0x8e919d))
                                                .child("Access your profile, cloud library, friends, and chat"),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("authm-close")
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .size(px(28.))
                                        .rounded(px(6.))
                                        .bg(rgb(0x1f1f29))
                                        .text_xs()
                                        .text_color(rgb(0xc8cad4))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgb(0x2c2c3a)))
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.show_auth_modal = false;
                                            this.auth_status = None;
                                            cx.notify();
                                        }))
                                        .child("✕"),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .p_4()
                                .rounded(px(9.))
                                .bg(rgb(0x111118))
                                .border_1()
                                .border_color(rgba(0xffffff10))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xf5f5f7))
                                        .child("Option 1 — Browser Sign In"),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .line_height(px(18.))
                                        .text_xs()
                                        .text_color(rgb(0x9a9da8))
                                        .child("Opens auth.hydralauncher.gg in your browser and registers the return handler automatically."),
                                )
                                .child(
                                    div()
                                        .pt_1()
                                        .child(
                                            div()
                                                .id("authm-browser")
                                                .w_full()
                                                .py(px(10.))
                                                .rounded(px(7.))
                                                .bg(rgb(0xfacc15))
                                                .text_center()
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(rgb(0x0a0a0c))
                                                .cursor_pointer()
                                                .hover(|s| s.bg(rgb(0xfde047)))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.open_browser_auth(cx);
                                                }))
                                                .child("Open Hydra Login in Browser"),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .p_4()
                                .rounded(px(9.))
                                .bg(rgb(0x111118))
                                .border_1()
                                .border_color(rgba(0xffffff10))
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(0xf5f5f7))
                                        .child("Option 2 — Paste Callback Link or Token"),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .whitespace_normal()
                                        .line_height(px(18.))
                                        .text_xs()
                                        .text_color(rgb(0x9a9da8))
                                        .child("If your browser doesn't redirect back automatically, copy the hydralauncher://auth?payload=... URL or payload and paste it here."),
                                )
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .pt_1()
                                        .w_full()
                                        .min_w_0()
                                        .child(div().flex_1().min_w_0().child(self.auth_input.clone()))
                                        .child(
                                            div()
                                                .id("authm-submit")
                                                .flex_shrink_0()
                                                .px_4()
                                                .py_2()
                                                .rounded(px(7.))
                                                .bg(if self.auth_busy { rgb(0x2a2a38) } else { rgb(0xf0f1f7) })
                                                .text_xs()
                                                .font_weight(FontWeight::SEMIBOLD)
                                                .text_color(if self.auth_busy { rgb(0x8e919d) } else { rgb(0x0a0a0c) })
                                                .cursor_pointer()
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if this.auth_busy {
                                                        return;
                                                    }
                                                    let raw = this.auth_input.read(cx).value.clone();
                                                    this.submit_auth_token(raw, cx);
                                                }))
                                                .child(if self.auth_busy { "Signing in..." } else { "Sign In" }),
                                        ),
                                ),
                        )
                        .when_some(self.auth_status.clone(), |el, st| {
                            el.child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .line_height(px(18.))
                                    .px_3()
                                    .py_2()
                                    .rounded(px(6.))
                                    .bg(rgba(0xfacc1518))
                                    .text_xs()
                                    .text_color(rgb(0xfde047))
                                    .child(st),
                            )
                        }),
                )
                .into_any_element(),
        )
    }

    fn render_chat_icon(&self, dark: bool) -> impl IntoElement {
        let p = if dark {
            self.chat_icon_dark.clone()
        } else {
            self.chat_icon_light.clone()
        };
        img(p).size(px(15.)).flex_shrink_0().object_fit(ObjectFit::Contain)
    }
}

fn format_bytes(b: u64) -> String {
    if b >= 1_073_741_824 {
        format!("{:.2} GB", b as f64 / 1_073_741_824.0)
    } else {
        format!("{:.1} MB", b as f64 / 1_048_576.0)
    }
}

fn format_num(n: usize) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out.chars().rev().collect()
}

fn format_playtime_mins(mins: u64) -> String {
    if mins == 0 {
        "Not played".to_string()
    } else if mins < 60 {
        format!("{}m played", mins)
    } else {
        format!("{}h {}m played", mins / 60, mins % 60)
    }
}

fn format_chat_time(iso: &str) -> String {
    if let Some(t_pos) = iso.find('T') {
        let rest = &iso[t_pos + 1..];
        if rest.len() >= 5 {
            return rest[..5].to_string();
        }
    }
    String::new()
}

impl Render for HydraApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.clear_img_cache {
            self.clear_img_cache = false;
            self.page_img_cache.update(cx, |cache, cx| cache.clear(window, cx));
            trim_heap();
        }
        let center = if let Page::Chat(ref fid) = self.page {
            div()
                .flex()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .bg(rgb(0x0f0f14))
                .child(self.render_chat(fid.as_deref(), cx))
                .into_any_element()
        } else {
            let body = match &self.page {
                Page::Home => self.render_home(cx).into_any_element(),
                Page::Catalogue => self.render_catalogue(cx).into_any_element(),
                Page::Library => self.render_library(cx).into_any_element(),
                Page::GameDetails(shop, oid, title) => {
                    self.render_game_details(shop, oid, title, cx).into_any_element()
                }
                Page::Downloads => self.render_downloads(cx).into_any_element(),
                Page::Friends => self.render_friends(cx).into_any_element(),
                Page::Profile(uid) => self.render_profile(uid, cx).into_any_element(),
                Page::Settings => self.render_settings(cx).into_any_element(),
                Page::Chat(_) => unreachable!(),
            };
            div()
                .id("main-scroll")
                .track_scroll(&self.main_scroll)
                .flex_1()
                .min_h_0()
                .min_w_0()
                .w_full()
                .overflow_y_scroll()
                .bg(linear_gradient(
                    180.,
                    linear_color_stop(rgb(0x111118), 0.0),
                    linear_color_stop(rgb(0x0a0a0f), 1.0),
                ))
                .child(
                    div()
                        .w_full()
                        .min_w_0()
                        .on_scroll_wheel(cx.listener(|this, ev: &ScrollWheelEvent, _, cx| {
                            this.handle_main_wheel(ev, cx);
                        }))
                        .child(body),
                )
                .into_any_element()
        };

        div()
            .relative()
            .flex()
            .flex_row()
            .size_full()
            .bg(rgb(0x0d0d12))
            .text_color(rgb(0xf5f5f7))
            .child(self.render_sidebar(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .h_full()
                    .min_w_0()
                    .min_h_0()
                    .child(self.render_header(cx))
                    .child(
                        image_cache(self.page_img_cache.clone())
                            .flex()
                            .flex_1()
                            .min_h_0()
                            .min_w_0()
                            .w_full()
                            .child(center),
                    ),
            )
            .when_some(self.render_download_modal(cx), |el, m| el.child(m))
            .when_some(self.render_auth_modal(cx), |el, m| el.child(m))
            .when_some(self.render_context_menu(window, cx), |el, m| el.child(m))
            .when_some(self.render_delete_confirm(cx), |el, m| el.child(m))
            .when_some(self.toast.clone(), |el, msg| {
                el.child(
                    div()
                        .absolute()
                        .bottom_4()
                        .right_5()
                        .px_4()
                        .py_2()
                        .rounded(px(8.))
                        .bg(rgba(0x181824f2))
                        .shadow_lg()
                        .text_xs()
                        .text_color(rgb(0xf0f1f7))
                        .child(msg),
                )
            })
    }
}
