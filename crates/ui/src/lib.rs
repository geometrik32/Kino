//! Screens and widgets of the Kino interface, as plain Dioxus components.
//!
//! Components take data and report user actions through `EventHandler`s; they
//! do no networking and no routing. The web app wires them to the API, and the
//! `kino-preview` tool renders them to static HTML for screenshots.

#![allow(non_snake_case)]

use std::rc::Rc;

use dioxus::html::{geometry::PixelsVector2D, MountedData, ScrollBehavior};
use dioxus::prelude::*;
use kino_core::{
    clock, episode_code, format_rating_short, image_url, rating_description, CastMember, ContinueItem, EpisodeRating,
    HomeFeed, ImageSize, MediaKind, PeerBadge, PersonDetails, PreloadItem, PreloadState, Progress, ReleaseAlert,
    RewatchMode, SearchResults, Season, SeasonRating, TitleDetails, TitleExtras, TitleStatus, TitleSummary, WatchParty,
};

/// The stylesheet all components rely on.
pub const STYLE: &str = include_str!("style.css");

/// Lightweight Material 3 motion script (ripples, bottom-sheet drag, smooth theme wave & image fade).
pub const MOTION_SCRIPT: &str = include_str!("motion.js");

/// Browser tab favicon: pure turquoise ring adapting to light/dark chrome.
pub const FAVICON_URI: &str = "data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 32 32'%3E%3Cstyle%3Ecircle%7Bstroke:%230B6B65%7D@media(prefers-color-scheme:dark)%7Bcircle%7Bstroke:%2338C6BD%7D%7D%3C/style%3E%3Ccircle cx='16' cy='16' r='10.5' fill='none' stroke-width='5'/%3E%3C/svg%3E";

mod account;
pub mod icons;
mod player;
mod releases;
mod tooltip;
pub use account::*;
pub use icons::{seeder_signal, Icon};
pub use player::*;
pub use releases::*;
use tooltip::{clear_active_tooltip, provide_tooltip_host, use_tip, ScrollTitle, TooltipLayer};

/// Large brand mark (smooth eagle profile inside a turquoise film-reel ring).
#[component]
pub fn BrandMark() -> Element {
    rsx! { div { class: "brand-mark", dangerous_inner_html: include_str!("brand.svg") } }
}

/// Compact turquoise ring mark without the eagle.
#[component]
pub fn RingMark() -> Element {
    rsx! { span { class: "ring-mark", dangerous_inner_html: include_str!("ring.svg") } }
}

/// Editorial brand plaque for the top bar: full eagle-in-ring emblem (44px desktop / 38px mobile)
/// paired with a balanced 2-line stacked title.
#[component]
pub fn BrandPlaque(on_click: EventHandler<()>) -> Element {
    rsx! {
        button { class: "brand-plaque", onclick: move |_| on_click.call(()),
            span { class: "brand-svg", "aria-hidden": "true", dangerous_inner_html: include_str!("brand.svg") }
            span { class: "brand-stack",
                span { class: "brand-top", "Орловский" }
                span { class: "brand-sub", "кинопоказ" }
            }
        }
    }
}

/// Top-level sections of the app.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Home,
    Search,
    Mine,
    Profile,
}

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Tab::Home => "Главная",
            Tab::Search => "Поиск",
            Tab::Mine => "Мои",
            Tab::Profile => "Профиль",
        }
    }

    fn icon_svg(self, active: bool) -> &'static str {
        match (self, active) {
            (Tab::Home, true) => icons::HOME_FILLED,
            (Tab::Home, false) => icons::HOME,
            (Tab::Search, true) => icons::SEARCH_ACTIVE,
            (Tab::Search, false) => icons::SEARCH,
            (Tab::Mine, true) => icons::BOOKMARK_FILLED,
            (Tab::Mine, false) => icons::BOOKMARK,
            (Tab::Profile, true) => icons::PERSON_FILLED,
            (Tab::Profile, false) => icons::PERSON,
        }
    }
}

/// Slots of the 4-tab mobile floating bottom bar.
const MOBILE_TABS: [Tab; 4] = [Tab::Home, Tab::Search, Tab::Mine, Tab::Profile];

fn hue(id: i64) -> i64 {
    (id.wrapping_mul(47)).rem_euclid(360)
}

/// Gradient used when a title has no image (demo data, or TMDB has none).
pub(crate) fn fallback_bg(id: i64) -> String {
    let h = hue(id);
    let h2 = (h + 40) % 360;
    format!("linear-gradient(160deg, hsl({h} 55% 38%), hsl({h2} 60% 16%))")
}

fn is_safe_tmdb_path(p: &str) -> bool {
    p.starts_with('/')
        && p.len() <= 128
        && p.bytes()
            .skip(1)
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_valid_imdb_id(id: &str) -> bool {
    id.starts_with("tt") && id.len() >= 4 && id.len() <= 16 && id[2..].bytes().all(|b| b.is_ascii_digit())
}

pub(crate) fn title_href(kind: MediaKind, tmdb_id: i64) -> String {
    format!("/?open={}_{tmdb_id}", kind.as_str())
}

pub(crate) fn person_href(id: i64) -> String {
    format!("/?person={id}")
}

fn encode_query_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(b));
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

pub(crate) fn shelf_href(id: &str) -> String {
    format!("/?shelf={}", encode_query_component(id))
}

/// True only for an unmodified primary click, allowing middle-click and Ctrl/Cmd-click to open links in new tabs on web.
#[cfg(target_arch = "wasm32")]
pub(crate) fn is_plain_primary_click(e: &Event<MouseData>) -> bool {
    let m = e.modifiers();
    let no_mods = !m.ctrl() && !m.meta() && !m.shift() && !m.alt();
    let primary = e
        .trigger_button()
        .is_none_or(|b| b == dioxus::html::input_data::MouseButton::Primary);
    no_mods && primary
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn is_plain_primary_click(_e: &Event<MouseData>) -> bool {
    true
}

#[cfg(target_arch = "wasm32")]
pub(crate) fn handle_aux_click(_e: Event<PointerData>) {}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn handle_aux_click(e: Event<PointerData>) {
    e.prevent_default();
}

fn backdrop_style(t: &TitleSummary) -> String {
    match &t.backdrop_path {
        Some(p) if is_safe_tmdb_path(p) => {
            let url = image_url(p, ImageSize::Backdrop);
            if !url.contains(['\'', '"', '\\', '(', ')', ';', '\n', '\r']) {
                return format!("background-image: url('{url}')");
            }
            format!("background-image: {}", fallback_bg(t.tmdb_id))
        }
        _ => format!("background-image: {}", fallback_bg(t.tmdb_id)),
    }
}

fn rating(t: &TitleSummary) -> Option<String> {
    t.rating.filter(|r| *r > 0.0).map(|r| format!("{r:.1}"))
}

fn kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "Фильм",
        MediaKind::Tv => "Сериал",
    }
}

fn minutes_left(p: &Progress) -> i64 {
    ((p.duration_sec - p.position_sec).max(0.0) / 60.0).round() as i64
}

fn format_left_short(mins: i64) -> String {
    if mins >= 60 {
        let h = mins / 60;
        let m = mins % 60;
        if m == 0 {
            format!("ост. {h} ч")
        } else {
            format!("ост. {h} ч {m} мин")
        }
    } else {
        format!("ост. {mins} мин")
    }
}

fn percent(p: &Progress) -> f64 {
    if p.duration_sec > 0.0 {
        (p.position_sec / p.duration_sec * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    }
}

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// Shows the user's Telegram photo when available and falls back to their initial on missing or failed loads.
#[component]
pub(crate) fn AvatarContent(initial: String, url: Option<String>, alt: String) -> Element {
    let mut failed_for = use_signal(|| None::<String>);
    let active_url = url.filter(|u| !u.is_empty() && failed_for().as_deref() != Some(u.as_str()));
    match active_url {
        Some(raw) => {
            let src = kino_core::asset_url(&raw);
            rsx! {
                img {
                    src: "{src}",
                    alt: "{alt}",
                    onerror: move |_| failed_for.set(Some(raw.clone())),
                }
            }
        }
        None => rsx! { "{initial}" },
    }
}

/// Banner shown at the top of native apps when a newer release is available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateBanner {
    pub version: String,
    pub downloading_pct: Option<u8>,
    pub installing: bool,
    pub error: Option<String>,
}

/// Actions for custom frameless desktop window controls (minimize, maximize/restore, close, drag).
#[derive(Clone, PartialEq)]
pub struct WindowChrome {
    pub maximized: bool,
    pub on_drag: EventHandler<()>,
    pub on_minimize: EventHandler<()>,
    pub on_toggle_maximize: EventHandler<()>,
    pub on_close: EventHandler<()>,
}

/// Invisible top drag strip for screens without the main topbar (loading, login).
#[component]
pub fn DesktopDragStrip(chrome: WindowChrome) -> Element {
    rsx! {
        div {
            class: "win-drag-strip",
            onmousedown: move |e| {
                if e.trigger_button() == Some(dioxus::html::input_data::MouseButton::Primary) {
                    chrome.on_drag.call(());
                }
            },
        }
    }
}

/// Minimal Antigravity-style window caption buttons anchored to the top-right corner on Desktop.
#[component]
pub fn WindowControls(chrome: WindowChrome) -> Element {
    let tip = use_tip();
    let max_title = if chrome.maximized {
        "Восстановить"
    } else {
        "Развернуть"
    };
    rsx! {
        div {
            class: "win-controls",
            onmousedown: move |e| e.stop_propagation(),
            button {
                class: "win-btn",
                r#type: "button",
                "aria-label": "Свернуть",
                onmounted: move |e| tip.mount(0, e.data()),
                onmouseenter: move |_| tip.show(0, "Свернуть"),
                onmouseleave: move |_| tip.hide(0),
                onmousedown: move |_| tip.hide(0),
                onclick: move |_| chrome.on_minimize.call(()),
                Icon { svg: icons::WIN_MIN, class: "ic win-ic" }
            }
            button {
                class: "win-btn",
                r#type: "button",
                "aria-label": "{max_title}",
                onmounted: move |e| tip.mount(1, e.data()),
                onmouseenter: move |_| tip.show(1, max_title),
                onmouseleave: move |_| tip.hide(1),
                onmousedown: move |_| tip.hide(1),
                onclick: move |_| chrome.on_toggle_maximize.call(()),
                Icon { svg: if chrome.maximized { icons::WIN_RESTORE } else { icons::WIN_MAX }, class: "ic win-ic" }
            }
            button {
                class: "win-btn close",
                r#type: "button",
                "aria-label": "Закрыть",
                onmounted: move |e| tip.mount(2, e.data()),
                onmouseenter: move |_| tip.show(2, "Закрыть"),
                onmouseleave: move |_| tip.hide(2),
                onmousedown: move |_| tip.hide(2),
                onclick: move |_| chrome.on_close.call(()),
                Icon { svg: icons::WIN_CLOSE, class: "ic win-ic" }
            }
        }
    }
}

/// Top bar on wide screens, bottom 4-tab bar (with circular Telegram avatar) on phones.
/// No custom UI back button: browser, Android swipe, and Telegram's native BackButton handle back navigation.
#[component]
pub fn Shell(
    tab: Option<Tab>,
    query: String,
    user_initial: String,
    #[props(default)] avatar_url: Option<String>,
    #[props(default)] dl_percent: Option<u8>,
    #[props(default)] update_banner: Option<UpdateBanner>,
    #[props(default)] on_install_update: Option<EventHandler<()>>,
    #[props(default)] on_dismiss_update: Option<EventHandler<()>>,
    #[props(default)] window_chrome: Option<WindowChrome>,
    #[props(default)] on_refresh: Option<EventHandler<()>>,
    #[props(default)] refreshing: bool,
    on_tab: EventHandler<Tab>,
    on_query: EventHandler<String>,
    children: Element,
) -> Element {
    let tip_host = provide_tooltip_host();
    let tip = use_tip();
    let is_search_tab = tab == Some(Tab::Search);
    let has_query = !query.is_empty();
    let header_cls = match (is_search_tab, window_chrome.is_some()) {
        (true, true) => "topbar is-search has-win-chrome",
        (true, false) => "topbar is-search",
        (false, true) => "topbar has-win-chrome",
        (false, false) => "topbar",
    };
    rsx! {
        header {
            class: "{header_cls}",
            onmounted: move |e| tip_host.mount_root(e.data()),
            onmousedown: move |e| {
                if let Some(chrome) = &window_chrome {
                    if e.trigger_button() == Some(dioxus::html::input_data::MouseButton::Primary) {
                        chrome.on_drag.call(());
                    }
                }
            },
            div { class: "top-left",
                div {
                    class: "top-brand-slot",
                    onmousedown: move |e| e.stop_propagation(),
                    BrandPlaque { on_click: move |_| on_tab.call(Tab::Home) }
                }
            }
            div { class: "top-center",
                div {
                    class: "search-box",
                    onmousedown: move |e| e.stop_propagation(),
                    span { class: "muted", "aria-hidden": "true", Icon { svg: icons::SEARCH, class: "ic sm" } }
                    input {
                        id: "kino-search-input",
                        r#type: "search",
                        "aria-label": "Поиск фильмов и сериалов",
                        placeholder: "Поиск фильмов и сериалов…",
                        value: "{query}",
                        oninput: move |e| on_query.call(e.value()),
                    }
                    if has_query {
                        button {
                            class: "clear-x",
                            r#type: "button",
                            "aria-label": "Очистить поиск",
                            onmounted: move |e| tip.mount(0, e.data()),
                            onmouseenter: move |_| tip.show(0, "Очистить поиск"),
                            onmouseleave: move |_| tip.hide(0),
                            onmousedown: move |_| tip.hide(0),
                            onclick: move |e| {
                                e.prevent_default();
                                e.stop_propagation();
                                on_query.call(String::new());
                            },
                            Icon { svg: icons::CLOSE, class: "ic xs" }
                        }
                    } else {
                        span { class: "kbd", "Ctrl K" }
                    }
                }
                if let Some(on_refresh) = on_refresh {
                    button {
                        class: if refreshing { "top-icon-btn desktop-only refresh-btn is-spinning" } else { "top-icon-btn desktop-only refresh-btn" },
                        r#type: "button",
                        "aria-label": "Обновить страницу",
                        onmounted: move |e| tip.mount(5, e.data()),
                        onmouseenter: move |_| tip.show(5, "Обновить страницу"),
                        onmouseleave: move |_| tip.hide(5),
                        onmousedown: move |e| {
                            tip.hide(5);
                            e.stop_propagation();
                        },
                        onclick: move |e| {
                            e.stop_propagation();
                            on_refresh.call(());
                        },
                        Icon { svg: icons::REFRESH, class: "ic sm" }
                    }
                }
            }
            div { class: "top-right",
                button {
                    class: if tab == Some(Tab::Mine) { "top-icon-btn desktop-only active" } else { "top-icon-btn desktop-only" },
                    "aria-label": "Мои",
                    onmounted: move |e| tip.mount(1, e.data()),
                    onmouseenter: move |_| tip.show(1, "Мои"),
                    onmouseleave: move |_| tip.hide(1),
                    onmousedown: move |e| {
                        tip.hide(1);
                        e.stop_propagation();
                    },
                    onclick: move |_| on_tab.call(Tab::Mine),
                    Icon { svg: if tab == Some(Tab::Mine) { icons::BOOKMARK_FILLED } else { icons::BOOKMARK }, class: "ic sm" }
                }
                if let Some(pct) = dl_percent {
                    button {
                        class: "dl-pill",
                        "aria-label": "Активная загрузка на сервер",
                        onmounted: move |e| tip.mount(2, e.data()),
                        onmouseenter: move |_| tip.show(2, "Активная загрузка на сервер"),
                        onmouseleave: move |_| tip.hide(2),
                        onmousedown: move |e| {
                            tip.hide(2);
                            e.stop_propagation();
                        },
                        onclick: move |_| on_tab.call(Tab::Profile),
                        Icon { svg: icons::DOWNLOAD, class: "ic sm" }
                        "{pct}%"
                    }
                }
                button {
                    class: if tab == Some(Tab::Profile) { "tg-avatar desktop-only active" } else { "tg-avatar desktop-only" },
                    "aria-label": "Профиль",
                    onmounted: move |e| tip.mount(3, e.data()),
                    onmouseenter: move |_| tip.show(3, "Профиль"),
                    onmouseleave: move |_| tip.hide(3),
                    onmousedown: move |e| {
                        tip.hide(3);
                        e.stop_propagation();
                    },
                    onclick: move |_| on_tab.call(Tab::Profile),
                    AvatarContent { initial: user_initial.clone(), url: avatar_url.clone(), alt: "Профиль".to_owned() }
                }
            }
        }
        main {
            class: if tab.is_none() { "content no-tabbar" } else { "content" },
            onmounted: move |_| { let _ = document::eval(MOTION_SCRIPT); },
            if let Some(upd) = update_banner {
                div { class: "update-banner",
                    div { class: "update-banner-l",
                        Icon { svg: icons::DOWNLOAD, class: "ic sm" }
                        div { class: "update-banner-txt",
                            if upd.installing {
                                strong { "Запускаем установку версии {upd.version}…" }
                            } else if let Some(pct) = upd.downloading_pct {
                                strong { "Скачиваем обновление {upd.version}… {pct}%" }
                            } else if let Some(err) = upd.error {
                                strong { "Не удалось обновить до {upd.version}" }
                                span { class: "update-banner-err", " · {err}" }
                            } else {
                                strong { "Доступна новая версия {upd.version}" }
                            }
                        }
                    }
                    div { class: "update-banner-r",
                        if !upd.installing && upd.downloading_pct.is_none() {
                            if let Some(cb) = on_install_update {
                                button {
                                    class: "btn primary sm",
                                    onclick: move |_| cb.call(()),
                                    "Обновить"
                                }
                            }
                            if let Some(cb) = on_dismiss_update {
                                button {
                                    class: "btn glass sm",
                                    "aria-label": "Позже",
                                    onmounted: move |e| tip.mount(4, e.data()),
                                    onmouseenter: move |_| tip.show(4, "Позже"),
                                    onmouseleave: move |_| tip.hide(4),
                                    onmousedown: move |_| tip.hide(4),
                                    onclick: move |_| cb.call(()),
                                    Icon { svg: icons::CLOSE, class: "ic xs" }
                                }
                            }
                        }
                    }
                }
            }
            {children}
        }
        if tab.is_some() {
            nav { class: "tabbar",
                for t in MOBILE_TABS {
                    button {
                        class: if tab == Some(t) { "active" } else { "" },
                        "aria-label": "{t.label()}",
                        onclick: move |_| on_tab.call(t),
                        span { class: "tab-pill",
                            if t == Tab::Profile && dl_percent.is_some() {
                                span { class: "tab-dot" }
                            }
                            Icon { svg: t.icon_svg(tab == Some(t)), class: "ic lg" }
                        }
                    }
                }
            }
        }
        TooltipLayer { host: tip_host }
        div {
            id: "kino-ptr",
            class: if refreshing { "ptr-pill is-refreshing" } else { "ptr-pill" },
            "aria-hidden": "true",
            span { class: "ptr-icon", Icon { svg: icons::REFRESH, class: "ic sm" } }
        }
    }
}

// ---------------------------------------------------------------------------
// Cards
// ---------------------------------------------------------------------------

fn peer_summary_line(p: &PeerBadge) -> String {
    let mut parts = vec![p.name.clone()];
    if p.watching_now {
        parts.push("смотрит сейчас".to_owned());
    } else if let Some(st) = p.status {
        parts.push(st.label().to_lowercase());
    }
    if let Some(r) = p.rating {
        parts.push(format!("★ {}", format_rating_short(r)));
    }
    parts.join(" · ")
}

fn peer_card_chip(peers: &[PeerBadge]) -> Option<(&'static str, String)> {
    let relevant: Vec<&PeerBadge> = peers
        .iter()
        .filter(|p| p.watching_now || p.status == Some(TitleStatus::Watched) || p.rating.is_some())
        .collect();
    if relevant.is_empty() {
        return None;
    }
    let label = if relevant.iter().any(|p| p.rating.is_some_and(|r| r >= 4.0)) {
        "Советуют"
    } else if relevant
        .iter()
        .any(|p| p.status == Some(TitleStatus::Watched) || p.rating.is_some())
    {
        "У друзей"
    } else {
        "Смотрят"
    };
    let tip = relevant
        .iter()
        .map(|p| peer_summary_line(p))
        .collect::<Vec<_>>()
        .join("\n");
    Some((label, tip))
}

/// Specific reason a title has status «Жду», shown as a distinct chip and dot on poster cards.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WaitTag {
    /// Official premiere has not arrived yet (or project is still in production / planned).
    Unreleased { label: String, tip: String },
    /// Premiere has already passed, but no good Russian 1080p+ release is available yet.
    NoRelease,
}

#[component]
pub fn PosterCard(
    item: TitleSummary,
    #[props(default)] status_badge: Option<TitleStatus>,
    #[props(default)] hide_status_badge: bool,
    #[props(default)] wait_tag: Option<WaitTag>,
    #[props(default)] rating_tooltip: Option<String>,
    on_open: EventHandler<TitleSummary>,
) -> Element {
    let tip = use_tip();
    let sub = match item.year {
        Some(y) => format!("{} · {y}", kind_label(item.kind)),
        None => kind_label(item.kind).to_owned(),
    };
    let rate = rating(&item);
    let eff_status = status_badge.or(if hide_status_badge { None } else { item.user_status });
    let has_my_rating = item.user_rating.is_some_and(|r| r > 0.0);
    let is_watched = eff_status == Some(TitleStatus::Watched) && !has_my_rating;
    let is_watching = eff_status == Some(TitleStatus::Watching);
    let is_dropped = eff_status == Some(TitleStatus::Dropped);
    let is_want = eff_status == Some(TitleStatus::Want);
    let is_wait_ep = eff_status == Some(TitleStatus::WaitingEpisode);
    let is_wait_rel = eff_status == Some(TitleStatus::WaitingRelease) && wait_tag.is_none();
    let already_watched = eff_status == Some(TitleStatus::Watched) || has_my_rating;
    let peer_chip = if already_watched {
        None
    } else {
        peer_card_chip(&item.peers)
    };
    let has_dots = item.preloaded
        || is_watched
        || is_watching
        || is_dropped
        || is_want
        || is_wait_ep
        || is_wait_rel
        || wait_tag.is_some()
        || peer_chip.is_some();
    let watched_tip = if item.kind == MediaKind::Tv {
        "Вы уже посмотрели этот сериал"
    } else {
        "Вы уже посмотрели этот фильм"
    };
    let dl_tip = "Скачан на сервер — запускается мгновенно";
    let href = title_href(item.kind, item.tmdb_id);
    let it = item.clone();
    rsx! {
        a {
            class: "poster",
            href: "{href}",
            onmousedown: move |_| tip.hide_all(),
            onclick: move |e: Event<MouseData>| {
                tip.hide_all();
                if is_plain_primary_click(&e) {
                    e.prevent_default();
                    on_open.call(it.clone());
                }
            },
            onauxclick: handle_aux_click,
            div { class: "img",
                if let Some(p) = &item.poster_path {
                    img { src: image_url(p, ImageSize::Poster), alt: "{item.title}", loading: "lazy" }
                } else {
                    div { class: "placeholder", style: "background: {fallback_bg(item.tmdb_id)}", "{item.title}" }
                }
                if has_dots {
                    div { class: "p-dots",
                        if item.preloaded {
                            span {
                                class: "p-dot dl",
                                onmounted: move |e| tip.mount(0, e.data()),
                                onmouseenter: move |_| tip.show(0, dl_tip),
                                onmouseleave: move |_| tip.hide(0),
                            }
                        }
                        if is_watched {
                            span {
                                class: "p-dot seen",
                                onmounted: move |e| tip.mount(1, e.data()),
                                onmouseenter: move |_| tip.show(1, watched_tip),
                                onmouseleave: move |_| tip.hide(1),
                            }
                        }
                        if is_watching {
                            span {
                                class: "p-dot watching",
                                onmounted: move |e| tip.mount(16, e.data()),
                                onmouseenter: move |_| tip.show(16, "В процессе просмотра"),
                                onmouseleave: move |_| tip.hide(16),
                            }
                        }
                        if is_dropped {
                            span {
                                class: "p-dot dropped",
                                onmounted: move |e| tip.mount(8, e.data()),
                                onmouseenter: move |_| tip.show(8, "Вы бросили этот тайтл"),
                                onmouseleave: move |_| tip.hide(8),
                            }
                        }
                        if is_want {
                            span {
                                class: "p-dot want",
                                onmounted: move |e| tip.mount(9, e.data()),
                                onmouseenter: move |_| tip.show(9, "В планах"),
                                onmouseleave: move |_| tip.hide(9),
                            }
                        }
                        if is_wait_ep {
                            span {
                                class: "p-dot waitep",
                                onmounted: move |e| tip.mount(12, e.data()),
                                onmouseenter: move |_| tip.show(12, "Жду следующую серию"),
                                onmouseleave: move |_| tip.hide(12),
                            }
                        }
                        if is_wait_rel {
                            span {
                                class: "p-dot waitrel",
                                onmounted: move |e| tip.mount(13, e.data()),
                                onmouseenter: move |_| tip.show(13, "Жду выхода"),
                                onmouseleave: move |_| tip.hide(13),
                            }
                        }
                        if let Some(ref wt) = wait_tag {
                            match wt {
                                WaitTag::Unreleased { tip: wt_tip, .. } => {
                                    let wt_tip = wt_tip.clone();
                                    rsx! {
                                        span {
                                            class: "p-dot unreleased",
                                            onmounted: move |e| tip.mount(18, e.data()),
                                            onmouseenter: move |_| tip.show(18, wt_tip.clone()),
                                            onmouseleave: move |_| tip.hide(18),
                                        }
                                    }
                                }
                                WaitTag::NoRelease => rsx! {
                                    span {
                                        class: "p-dot norelease",
                                        onmounted: move |e| tip.mount(19, e.data()),
                                        onmouseenter: move |_| tip.show(19, "Премьера уже прошла, но хорошей раздачи пока нет"),
                                        onmouseleave: move |_| tip.hide(19),
                                    }
                                },
                            }
                        }
                        if let Some((_, ref peer_tip)) = peer_chip {
                            {
                                let p_tip = peer_tip.clone();
                                rsx! {
                                    span {
                                        class: "p-dot peers",
                                        onmounted: move |e| tip.mount(2, e.data()),
                                        onmouseenter: move |_| tip.show(2, p_tip.clone()),
                                        onmouseleave: move |_| tip.hide(2),
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(ur) = item.user_rating.filter(|r| *r > 0.0) {
                    {
                        let r_txt = format_rating_short(ur);
                        let r_tip = match rating_tooltip.as_deref() {
                            Some(prefix) => format!("{prefix}: ★ {r_txt} из 5"),
                            None => format!("Моя оценка: ★ {r_txt} из 5"),
                        };
                        let rate_cls = if rating_tooltip.is_some() { "p-badge rate peer" } else { "p-badge rate mine" };
                        rsx! {
                            span {
                                class: "{rate_cls}",
                                onmounted: move |e| tip.mount(3, e.data()),
                                onmouseenter: move |_| tip.show(3, r_tip.clone()),
                                onmouseleave: move |_| tip.hide(3),
                                "★ {r_txt}"
                            }
                        }
                    }
                } else if let Some(r) = rate {
                    {
                        let r_tip = format!("Рейтинг IMDb / TMDB: {r} из 10");
                        rsx! {
                            span {
                                class: "p-badge rate",
                                onmounted: move |e| tip.mount(4, e.data()),
                                onmouseenter: move |_| tip.show(4, r_tip.clone()),
                                onmouseleave: move |_| tip.hide(4),
                                "{r}"
                            }
                        }
                    }
                }
            }
            ScrollTitle { title: item.title.clone() }
            div { class: "sub", "{sub}" }
            if has_dots {
                div { class: "p-chips",
                    if item.preloaded {
                        span {
                            class: "p-chip dl",
                            onmounted: move |e| tip.mount(5, e.data()),
                            onmouseenter: move |_| tip.show(5, dl_tip),
                            onmouseleave: move |_| tip.hide(5),
                            span { class: "p-chip-dot" }
                            span { "Скачан" }
                        }
                    }
                    if is_watched {
                        span {
                            class: "p-chip seen",
                            onmounted: move |e| tip.mount(6, e.data()),
                            onmouseenter: move |_| tip.show(6, watched_tip),
                            onmouseleave: move |_| tip.hide(6),
                            span { class: "p-chip-dot" }
                            span { "Просмотрен" }
                        }
                    }
                    if is_watching {
                        span {
                            class: "p-chip watching",
                            onmounted: move |e| tip.mount(17, e.data()),
                            onmouseenter: move |_| tip.show(17, "В процессе просмотра"),
                            onmouseleave: move |_| tip.hide(17),
                            span { class: "p-chip-dot" }
                            span { "В процессе" }
                        }
                    }
                    if is_dropped {
                        span {
                            class: "p-chip dropped",
                            onmounted: move |e| tip.mount(10, e.data()),
                            onmouseenter: move |_| tip.show(10, "Вы бросили этот тайтл"),
                            onmouseleave: move |_| tip.hide(10),
                            span { class: "p-chip-dot" }
                            span { "Брошен" }
                        }
                    }
                    if is_want {
                        span {
                            class: "p-chip want",
                            onmounted: move |e| tip.mount(11, e.data()),
                            onmouseenter: move |_| tip.show(11, "В планах"),
                            onmouseleave: move |_| tip.hide(11),
                            span { class: "p-chip-dot" }
                            span { "В планах" }
                        }
                    }
                    if is_wait_ep {
                        span {
                            class: "p-chip waitep",
                            onmounted: move |e| tip.mount(14, e.data()),
                            onmouseenter: move |_| tip.show(14, "Жду следующую серию"),
                            onmouseleave: move |_| tip.hide(14),
                            span { class: "p-chip-dot" }
                            span { "Жду серию" }
                        }
                    }
                    if is_wait_rel {
                        span {
                            class: "p-chip waitrel",
                            onmounted: move |e| tip.mount(15, e.data()),
                            onmouseenter: move |_| tip.show(15, "Жду выхода"),
                            onmouseleave: move |_| tip.hide(15),
                            span { class: "p-chip-dot" }
                            span { "Жду выхода" }
                        }
                    }
                    if let Some(ref wt) = wait_tag {
                        match wt {
                            WaitTag::Unreleased { label, tip: wt_tip } => {
                                let wt_tip = wt_tip.clone();
                                rsx! {
                                    span {
                                        class: "p-chip unreleased",
                                        onmounted: move |e| tip.mount(20, e.data()),
                                        onmouseenter: move |_| tip.show(20, wt_tip.clone()),
                                        onmouseleave: move |_| tip.hide(20),
                                        span { class: "p-chip-dot" }
                                        span { "{label}" }
                                    }
                                }
                            }
                            WaitTag::NoRelease => rsx! {
                                span {
                                    class: "p-chip norelease",
                                    onmounted: move |e| tip.mount(21, e.data()),
                                    onmouseenter: move |_| tip.show(21, "Премьера уже прошла, но хорошей раздачи (от 1080p с русской озвучкой) пока нет"),
                                    onmouseleave: move |_| tip.hide(21),
                                    span { class: "p-chip-dot" }
                                    span { "Нет раздачи" }
                                }
                            },
                        }
                    }
                    if let Some((peer_lbl, peer_tip)) = peer_chip {
                        span {
                            class: "p-chip peers",
                            onmounted: move |e| tip.mount(7, e.data()),
                            onmouseenter: move |_| tip.show(7, peer_tip.clone()),
                            onmouseleave: move |_| tip.hide(7),
                            span { class: "p-chip-dot" }
                            span { "{peer_lbl}" }
                        }
                    }
                }
            }
        }
    }
}

/// Live watch-party card in the same 16:9 frame style as `ContinueCard`.
#[component]
pub fn WatchPartyCard(party: WatchParty, on_join: EventHandler<WatchParty>) -> Element {
    let title = party
        .title
        .as_ref()
        .map(|t| t.title.as_str())
        .unwrap_or(if party.target.kind == MediaKind::Tv {
            "Сериал"
        } else {
            "Фильм"
        });
    let bg = match party.title.as_ref() {
        Some(t) => backdrop_style(t),
        None => format!("background-image: {}", fallback_bg(party.target.tmdb_id)),
    };
    let pos = clock(party.position_sec);
    let dur = party.duration_sec.filter(|d| d.is_finite() && *d > 0.0);
    let pct = dur.map(|d| (party.position_sec / d * 100.0).clamp(0.0, 100.0));
    let time_txt = match dur {
        Some(d) => format!("{pos} / {}", clock(d)),
        None => pos,
    };
    let pill_text = if party.target.kind == MediaKind::Tv {
        format!("{} · {time_txt}", episode_code(party.season, party.episode))
    } else {
        time_txt
    };
    let join_party = party.clone();
    rsx! {
        div { class: "cw-card wp-card",
            button {
                class: "cw-thumb wp-thumb",
                r#type: "button",
                onclick: move |_| on_join.call(join_party.clone()),
                div { class: "cw-bg", style: "{bg}" }
                div { class: "cw-scrim" }
                div { class: "wp-top-host",
                    span { class: "wp-host-pill",
                        span { class: "live-dot" }
                        span { "{party.host_name}" }
                    }
                }
                div { class: if pct.is_some() { "cw-overlay-meta has-bar" } else { "cw-overlay-meta" },
                    span { class: "cw-time-pill", "{pill_text}" }
                    span { class: "wp-join-pill", "Войти" }
                }
                if let Some(p) = pct {
                    div { class: "cw-inset-bar",
                        div { style: "width: {p:.1}%" }
                    }
                }
            }
            div { class: "cw-foot",
                button {
                    class: "cw-title",
                    r#type: "button",
                    onclick: move |_| on_join.call(party.clone()),
                    "{title}"
                }
            }
        }
    }
}

/// Newly available movie or series episode alert card in the 16:9 backdrop frame style.
#[component]
pub fn ReleaseAlertCard(
    alert: ReleaseAlert,
    on_play: EventHandler<ReleaseAlert>,
    on_dismiss: EventHandler<ReleaseAlert>,
    #[props(default)] on_open: Option<EventHandler<(MediaKind, i64)>>,
) -> Element {
    let tip = use_tip();
    let title = alert.title.as_ref().map(|t| t.title.clone()).unwrap_or_else(|| {
        if alert.kind == MediaKind::Tv {
            "Сериал".into()
        } else {
            "Фильм".into()
        }
    });
    let bg = match alert.title.as_ref() {
        Some(t) => backdrop_style(t),
        None => format!("background-image: {}", fallback_bg(alert.tmdb_id)),
    };
    let badge_prefix = if alert.is_early {
        "На торрентах"
    } else {
        "Релиз"
    };
    let badge_txt = if !alert.badge.trim().is_empty() {
        alert.badge.clone()
    } else if alert.kind == MediaKind::Tv && alert.season > 0 && alert.episode > 0 {
        format!("{badge_prefix} · {}", episode_code(alert.season, alert.episode))
    } else {
        badge_prefix.to_owned()
    };
    let badge_cls = if alert.is_early { "ra-badge early" } else { "ra-badge" };
    let (kind, tmdb_id) = (alert.kind, alert.tmdb_id);
    let href = title_href(kind, tmdb_id);
    let a_play = alert.clone();
    let a_play_title = alert.clone();
    let a_dismiss = alert.clone();
    let meta = alert.release_meta.clone();
    rsx! {
        div { class: "cw-card ra-card",
            div { class: "cw-thumb",
                a {
                    class: "cw-thumb-link",
                    href: "{href}",
                    onclick: move |e: Event<MouseData>| {
                        if is_plain_primary_click(&e) {
                            e.prevent_default();
                            on_play.call(a_play.clone());
                        }
                    },
                    onauxclick: handle_aux_click,
                    div { class: "cw-bg", style: "{bg}" }
                    div { class: "cw-scrim" }
                    div { class: "wp-top-host",
                        span { class: "{badge_cls}",
                            span { class: "ra-dot" }
                            span { "{badge_txt}" }
                        }
                    }
                    div { class: "cw-overlay-meta",
                        if let Some(m) = &meta {
                            span { class: "cw-time-pill", "{m}" }
                        } else {
                            span {}
                        }
                        span { class: "wp-join-pill", "Смотреть" }
                    }
                }
                div { class: "cw-top-acts",
                    if let Some(open_cb) = on_open {
                        a {
                            class: "glass-circle",
                            href: "{href}",
                            "aria-label": "Открыть страницу",
                            onmounted: move |e| tip.mount(0, e.data()),
                            onmouseenter: move |_| tip.show(0, "Открыть страницу"),
                            onmouseleave: move |_| tip.hide(0),
                            onmousedown: move |_| tip.hide(0),
                            onclick: move |e: Event<MouseData>| {
                                tip.hide(0);
                                e.stop_propagation();
                                if is_plain_primary_click(&e) {
                                    e.prevent_default();
                                    open_cb.call((kind, tmdb_id));
                                }
                            },
                            onauxclick: handle_aux_click,
                            Icon { svg: icons::INFO, class: "ic sm" }
                        }
                    }
                    button {
                        class: "glass-circle",
                        r#type: "button",
                        "aria-label": "Скрыть уведомление",
                        onmounted: move |e| tip.mount(1, e.data()),
                        onmouseenter: move |_| tip.show(1, "Скрыть уведомление"),
                        onmouseleave: move |_| tip.hide(1),
                        onmousedown: move |_| tip.hide(1),
                        onclick: move |e| {
                            tip.hide(1);
                            e.stop_propagation();
                            on_dismiss.call(a_dismiss.clone());
                        },
                        Icon { svg: icons::CLOSE, class: "ic sm" }
                    }
                }
            }
            div { class: "cw-foot",
                a {
                    class: "cw-title",
                    href: "{href}",
                    onclick: move |e: Event<MouseData>| {
                        if is_plain_primary_click(&e) {
                            e.prevent_default();
                            if let Some(open_cb) = on_open {
                                open_cb.call((kind, tmdb_id));
                            } else {
                                on_play.call(a_play_title.clone());
                            }
                        }
                    },
                    onauxclick: handle_aux_click,
                    ScrollTitle { title, class: "cw-title-scroll".to_owned() }
                }
            }
        }
    }
}

/// "Continue watching" card: clean 16:9 frame (no giant center Play button),
/// top-right `ⓘ` and `⋯` actions, bottom-left time-left pill, and detached inset rounded progress bar.
#[component]
pub fn ContinueCard(
    item: ContinueItem,
    on_play: EventHandler<ContinueItem>,
    on_drop: EventHandler<ContinueItem>,
    #[props(default)] on_open: Option<EventHandler<(MediaKind, i64)>>,
) -> Element {
    let mut menu_open = use_signal(|| false);
    let tip = use_tip();
    let p = &item.last;
    let name = item
        .title
        .as_ref()
        .map(|t| t.title.clone())
        .unwrap_or_else(|| "Без названия".into());
    let (pill_text, pct) = match (p.kind, item.next_episode) {
        (MediaKind::Tv, Some((s, e))) => (format!("Далее · {}", episode_code(s, e)), 0.0),
        (MediaKind::Tv, None) => (
            format!(
                "{} · {}",
                episode_code(p.season, p.episode),
                format_left_short(minutes_left(p))
            ),
            percent(p),
        ),
        (MediaKind::Movie, _) => (format_left_short(minutes_left(p)), percent(p)),
    };
    let bg = match item.title.as_ref() {
        Some(t) => backdrop_style(t),
        None => format!("background-image: {}", fallback_bg(p.tmdb_id)),
    };
    let release = p.release.as_ref().and_then(|r| r.title.clone());
    let (kind, tmdb_id) = (p.kind, p.tmdb_id);
    let href = title_href(kind, tmdb_id);
    let it_play = item.clone();
    let it_drop = item.clone();
    let it_drop_menu = item.clone();
    rsx! {
        div { class: "cw-card",
            div { class: "cw-thumb",
                a {
                    class: "cw-thumb-link",
                    href: "{href}",
                    onclick: move |e: Event<MouseData>| {
                        if menu_open() {
                            e.prevent_default();
                            menu_open.set(false);
                        } else if is_plain_primary_click(&e) {
                            e.prevent_default();
                            on_play.call(it_play.clone());
                        }
                    },
                    onauxclick: handle_aux_click,
                    div { class: "cw-bg", style: "{bg}" }
                    div { class: "cw-scrim" }
                    div { class: if pct > 0.0 { "cw-overlay-meta has-bar" } else { "cw-overlay-meta" },
                        span { class: "cw-time-pill", "{pill_text}" }
                        if item.stale {
                            span { class: "cw-stale-pill", "Давно не смотрели" }
                        }
                    }
                    if pct > 0.0 {
                        div { class: "cw-inset-bar",
                            div { style: "width: {pct:.1}%" }
                        }
                    }
                }
                div { class: "cw-top-acts",
                    if let Some(open_cb) = on_open {
                        a {
                            class: "glass-circle",
                            href: "{href}",
                            "aria-label": "Открыть страницу",
                            onmounted: move |e| tip.mount(0, e.data()),
                            onmouseenter: move |_| tip.show(0, "Открыть страницу"),
                            onmouseleave: move |_| tip.hide(0),
                            onmousedown: move |_| tip.hide(0),
                            onclick: move |e: Event<MouseData>| {
                                tip.hide(0);
                                e.stop_propagation();
                                if is_plain_primary_click(&e) {
                                    e.prevent_default();
                                    menu_open.set(false);
                                    open_cb.call((kind, tmdb_id));
                                }
                            },
                            onauxclick: handle_aux_click,
                            Icon { svg: icons::INFO, class: "ic sm" }
                        }
                    }
                    button {
                        class: "glass-circle",
                        "aria-label": "Действия",
                        onmounted: move |e| tip.mount(1, e.data()),
                        onmouseenter: move |_| tip.show(1, "Действия"),
                        onmouseleave: move |_| tip.hide(1),
                        onmousedown: move |_| tip.hide(1),
                        onclick: move |e| {
                            tip.hide(1);
                            e.stop_propagation();
                            menu_open.toggle();
                        },
                        Icon { svg: icons::MORE, class: "ic sm" }
                    }
                }
            }
            if menu_open() {
                div {
                    class: "dd-backdrop",
                    onclick: move |e| {
                        e.stop_propagation();
                        menu_open.set(false);
                    },
                }
                div {
                    class: "cw-pop",
                    onclick: move |e| e.stop_propagation(),
                    if let Some(open_cb) = on_open {
                        a {
                            class: "cw-pop-item",
                            href: "{href}",
                            onclick: move |e: Event<MouseData>| {
                                if is_plain_primary_click(&e) {
                                    e.prevent_default();
                                    menu_open.set(false);
                                    open_cb.call((kind, tmdb_id));
                                }
                            },
                            onauxclick: handle_aux_click,
                            Icon { svg: icons::INFO, class: "ic sm" }
                            "Страница тайтла"
                        }
                    }
                    button {
                        class: "cw-pop-item warn",
                        onclick: move |_| {
                            menu_open.set(false);
                            on_drop.call(it_drop_menu.clone());
                        },
                        Icon { svg: icons::CLOSE, class: "ic sm" }
                        "Убрать из списка"
                    }
                }
            }
            div { class: "cw-foot",
                a {
                    class: "cw-title",
                    href: "{href}",
                    onclick: move |e: Event<MouseData>| {
                        if is_plain_primary_click(&e) {
                            e.prevent_default();
                            if let Some(open_cb) = on_open {
                                open_cb.call((kind, tmdb_id));
                            } else {
                                on_play.call(item.clone());
                            }
                        }
                    },
                    onauxclick: handle_aux_click,
                    ScrollTitle { title: name, class: "cw-title-scroll".to_owned() }
                }
                if item.stale {
                    button {
                        class: "cw-drop",
                        onclick: move |_| on_drop.call(it_drop.clone()),
                        "Убрать"
                    }
                }
            }
            if let Some(r) = release {
                div { class: "cw-rel", "{r}" }
            }
        }
    }
}

/// Horizontal scrollable row with desktop ‹ / › navigation buttons and mobile swipe support.
#[component]
pub fn ScrollRow(
    #[props(default = "row".to_owned())] row_class: String,
    items_len: usize,
    #[props(default)] has_more: bool,
    #[props(default)] on_near_end: Option<EventHandler<()>>,
    #[props(default)] initial_scroll_left: f64,
    #[props(default)] on_scroll_left: Option<EventHandler<f64>>,
    children: Element,
) -> Element {
    let mut mounted = use_signal(|| None::<Rc<MountedData>>);
    let mut can_prev = use_signal(|| false);
    let mut can_next = use_signal(|| false);
    let mut restored = use_signal(|| false);
    let tip = use_tip();

    // Re-measure overflow whenever items change (e.g. after appending page 2).
    use_effect(use_reactive((&items_len,), move |_| {
        let el = mounted();
        if let Some(el) = el {
            spawn(async move {
                if let (Ok(offset), Ok(size), Ok(rect)) = (
                    el.get_scroll_offset().await,
                    el.get_scroll_size().await,
                    el.get_client_rect().await,
                ) {
                    let w = rect.width();
                    can_prev.set(offset.x > 8.0);
                    can_next.set(offset.x + w < size.width - 8.0);
                }
            });
        }
    }));

    let scroll_by = move |dir: f64| {
        let Some(el) = mounted() else { return };
        let on_near_end = on_near_end;
        spawn(async move {
            let (Ok(offset), Ok(size), Ok(rect)) = (
                el.get_scroll_offset().await,
                el.get_scroll_size().await,
                el.get_client_rect().await,
            ) else {
                return;
            };
            let w = rect.width();
            let max_left = (size.width - w).max(0.0);
            let stride = if w > 0.0 { w + 16.0 } else { 240.0 };
            let target = (offset.x + dir * stride).clamp(0.0, max_left);
            can_prev.set(target > 8.0);
            can_next.set(target + w < size.width - 8.0);
            let _ = el
                .scroll(PixelsVector2D::new(target, offset.y), ScrollBehavior::Smooth)
                .await;
            if dir > 0.0 && has_more && target + w >= size.width - 360.0 {
                if let Some(cb) = on_near_end {
                    cb.call(());
                }
            }
        });
    };

    rsx! {
        div { class: "row-wrap",
            if can_prev() {
                button {
                    class: "row-nav prev",
                    "aria-label": "Прокрутить назад",
                    onmounted: move |e| tip.mount(0, e.data()),
                    onmouseenter: move |_| tip.show(0, "Прокрутить назад"),
                    onmouseleave: move |_| tip.hide(0),
                    onmousedown: move |_| tip.hide(0),
                    onclick: move |_| scroll_by(-1.0),
                    Icon { svg: icons::CHEV_L, class: "ic" }
                }
            }
            div {
                class: "{row_class}",
                onmounted: move |e| {
                    let data = e.data();
                    mounted.set(Some(data.clone()));
                    if !*restored.peek() && initial_scroll_left > 1.0 {
                        restored.set(true);
                        let target_x = initial_scroll_left;
                        spawn(async move {
                            let _ = data
                                .scroll(PixelsVector2D::new(target_x, 0.0), ScrollBehavior::Instant)
                                .await;
                            if let (Ok(offset), Ok(size), Ok(rect)) = (
                                data.get_scroll_offset().await,
                                data.get_scroll_size().await,
                                data.get_client_rect().await,
                            ) {
                                let w = rect.width();
                                can_prev.set(offset.x > 8.0);
                                can_next.set(offset.x + w < size.width - 8.0);
                            }
                        });
                    }
                },
                onscroll: move |e| {
                    clear_active_tooltip();
                    let left = e.scroll_left();
                    if let Some(cb) = on_scroll_left {
                        cb.call(left);
                    }
                    let width = f64::from(e.scroll_width());
                    let client = f64::from(e.client_width());
                    let next_prev = left > 8.0;
                    let next_next = left + client < width - 8.0;
                    if next_prev != *can_prev.peek() {
                        can_prev.set(next_prev);
                    }
                    if next_next != *can_next.peek() {
                        can_next.set(next_next);
                    }
                    if has_more && left + client >= width - 360.0 {
                        if let Some(cb) = on_near_end {
                            cb.call(());
                        }
                    }
                },
                {children}
            }
            if can_next() || has_more {
                button {
                    class: "row-nav next",
                    "aria-label": "Прокрутить вперёд",
                    onmounted: move |e| tip.mount(1, e.data()),
                    onmouseenter: move |_| tip.show(1, "Прокрутить вперёд"),
                    onmouseleave: move |_| tip.hide(1),
                    onmousedown: move |_| tip.hide(1),
                    onclick: move |_| scroll_by(1.0),
                    Icon { svg: icons::CHEV_R, class: "ic" }
                }
            }
        }
    }
}

#[component]
pub fn PosterRow(
    #[props(default)] shelf_id: String,
    title: String,
    #[props(default)] subtitle: Option<String>,
    items: Vec<TitleSummary>,
    #[props(default)] has_more: bool,
    #[props(default)] loading_more: bool,
    on_open: EventHandler<TitleSummary>,
    #[props(default)] on_load_more: Option<EventHandler<()>>,
    #[props(default)] on_open_all: Option<EventHandler<()>>,
    #[props(default)] on_load_more_shelf: Option<EventHandler<String>>,
    #[props(default)] on_open_shelf: Option<EventHandler<(String, String, Option<String>)>>,
    #[props(default)] initial_scroll_left: f64,
    #[props(default)] on_scroll_left: Option<EventHandler<f64>>,
) -> Element {
    let raw_len = items.len();
    let mut card_limit = use_signal(|| if initial_scroll_left > 1.0 { usize::MAX } else { 6usize });
    let mut expanding = use_signal(|| false);
    use_effect(use_reactive!(|raw_len| {
        let cur = card_limit();
        if raw_len > cur && !*expanding.peek() {
            expanding.set(true);
            spawn(async move {
                let _ = document::eval(
                    "await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(() => r()))); return 0;",
                )
                .await;
                card_limit.set(cur.saturating_add(7));
                expanding.set(false);
            });
        }
    }));
    let items_len = raw_len.min(card_limit());
    let has_open_all = on_open_all.is_some() || (on_open_shelf.is_some() && !shelf_id.is_empty());
    let sid_more = shelf_id.clone();
    let near_end = use_callback(move |_: ()| {
        if let Some(cb) = on_load_more {
            cb.call(());
        } else if let Some(cb) = on_load_more_shelf {
            cb.call(sid_more.clone());
        }
    });
    let near_end_opt = (on_load_more.is_some() || on_load_more_shelf.is_some()).then_some(near_end);
    let sid_btn = shelf_id.clone();
    let title_btn = title.clone();
    let sub_btn = subtitle.clone();
    let sid_card = shelf_id.clone();
    let title_card = title.clone();
    let sub_card = subtitle.clone();
    let shelf_link = (!shelf_id.is_empty()).then(|| shelf_href(&shelf_id));
    rsx! {
        section { class: "section",
            div { class: "row-head",
                div { class: "row-titles",
                    h2 { "{title}" }
                    if let Some(sub) = subtitle {
                        span { class: "row-sub", "{sub}" }
                    }
                }
                if has_open_all {
                    if let Some(href) = &shelf_link {
                        a {
                            class: "row-all",
                            href: "{href}",
                            onclick: move |e: Event<MouseData>| {
                                if is_plain_primary_click(&e) {
                                    e.prevent_default();
                                    if let Some(open_all) = on_open_all {
                                        open_all.call(());
                                    } else if let Some(cb) = on_open_shelf {
                                        cb.call((sid_btn.clone(), title_btn.clone(), sub_btn.clone()));
                                    }
                                }
                            },
                            onauxclick: handle_aux_click,
                            "Все"
                            Icon { svg: icons::CHEV_R, class: "ic sm" }
                        }
                    } else {
                        button {
                            class: "row-all",
                            onclick: move |_| {
                                if let Some(open_all) = on_open_all {
                                    open_all.call(());
                                }
                            },
                            "Все"
                            Icon { svg: icons::CHEV_R, class: "ic sm" }
                        }
                    }
                }
            }
            ScrollRow {
                row_class: "row".to_owned(),
                items_len,
                has_more,
                on_near_end: near_end_opt,
                initial_scroll_left,
                on_scroll_left: Some(Callback::new(move |left: f64| {
                    if left > 4.0 && *card_limit.peek() < raw_len {
                        card_limit.set(usize::MAX);
                    }
                    if let Some(cb) = on_scroll_left {
                        cb.call(left);
                    }
                })),
                for item in items.into_iter().take(items_len) {
                    PosterCard { key: "{item.kind.as_str()}{item.tmdb_id}", item, on_open }
                }
                if loading_more {
                    for i in 0..2 {
                        div { key: "skel-{i}", class: "poster skel",
                            div { class: "img skel-box" }
                            div { class: "skel-line" }
                            div { class: "skel-line short" }
                        }
                    }
                }
                if has_open_all {
                    if let Some(href) = &shelf_link {
                        a {
                            class: "poster poster-all",
                            href: "{href}",
                            onclick: move |e: Event<MouseData>| {
                                if is_plain_primary_click(&e) {
                                    e.prevent_default();
                                    if let Some(open_all) = on_open_all {
                                        open_all.call(());
                                    } else if let Some(cb) = on_open_shelf {
                                        cb.call((sid_card.clone(), title_card.clone(), sub_card.clone()));
                                    }
                                }
                            },
                            onauxclick: handle_aux_click,
                            div { class: "img",
                                div { class: "all-box",
                                    span { class: "all-arrow", Icon { svg: icons::CHEV_R, class: "ic lg" } }
                                    span { class: "all-label", "Все" }
                                }
                            }
                            div { class: "name", "Смотреть все" }
                            div { class: "sub", if has_more { "Открыть каталог" } else { "Показать списком" } }
                        }
                    } else {
                        button {
                            class: "poster poster-all",
                            onclick: move |_| {
                                if let Some(open_all) = on_open_all {
                                    open_all.call(());
                                }
                            },
                            div { class: "img",
                                div { class: "all-box",
                                    span { class: "all-arrow", Icon { svg: icons::CHEV_R, class: "ic lg" } }
                                    span { class: "all-label", "Все" }
                                }
                            }
                            div { class: "name", "Смотреть все" }
                            div { class: "sub", if has_more { "Открыть каталог" } else { "Показать списком" } }
                        }
                    }
                }
            }
        }
    }
}

#[component]
pub fn GridSkeleton(#[props(default = 12)] count: usize) -> Element {
    rsx! {
        div { class: "grid",
            for i in 0..count {
                div { key: "grid-skel-{i}", class: "poster skel",
                    div { class: "img skel-box" }
                    div { class: "skel-line" }
                    div { class: "skel-line short" }
                }
            }
        }
    }
}

#[component]
pub fn ListSkeleton(#[props(default = 4)] count: usize) -> Element {
    rsx! {
        div { class: "skel-list",
            for i in 0..count {
                div { key: "list-skel-{i}", class: "skel-row",
                    div { class: "skel-title" }
                    div { class: "skel-line" }
                    div { class: "skel-line short" }
                }
            }
        }
    }
}

#[component]
pub fn TitleSkeleton() -> Element {
    rsx! {
        section { class: "section",
            div { class: "skel-box", style: "height: 220px; border-radius: 16px; margin-bottom: 18px;" }
            div { class: "skel-title" }
            div { class: "skel-line" }
            div { class: "skel-line" }
            div { class: "skel-line short" }
        }
        ShelfSkeleton {}
    }
}

#[component]
fn ShelfSkeleton() -> Element {
    rsx! {
        section { class: "section",
            div { class: "skel-title" }
            div { class: "row-wrap",
                div { class: "row",
                    for i in 0..7 {
                        div { key: "row-skel-{i}", class: "poster skel",
                            div { class: "img skel-box" }
                            div { class: "skel-line" }
                            div { class: "skel-line short" }
                        }
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Screens
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq)]
enum CarouselSlide {
    Alert(ReleaseAlert),
    Want(TitleSummary),
}

fn build_carousel_slides(release_alerts: &[ReleaseAlert], want_items: &[TitleSummary]) -> Vec<CarouselSlide> {
    let mut slides: Vec<CarouselSlide> = Vec::new();
    let mut seen: std::collections::HashSet<(MediaKind, i64)> = std::collections::HashSet::new();
    for a in release_alerts.iter().take(4) {
        seen.insert((a.kind, a.tmdb_id));
        slides.push(CarouselSlide::Alert(a.clone()));
    }
    for t in want_items.iter() {
        if slides.len() >= 6 {
            break;
        }
        if seen.insert((t.kind, t.tmdb_id)) {
            slides.push(CarouselSlide::Want(t.clone()));
        }
    }
    slides
}

const TRAILER_LIFECYCLE_JS: &str = r#"
if (!window.__kinoTrailerLifecycle) {
  window.__kinoTrailerLifecycle = true;
  window.__kinoPauseTrailers = () => {
    if (window.__kinoHcTimer) { clearTimeout(window.__kinoHcTimer); window.__kinoHcTimer = null; }
    document.querySelectorAll('video.trailer-video').forEach((v) => v.pause());
  };
  window.__kinoResumeTrailers = () => {
    if (document.hidden) return;
    document.querySelectorAll('video.trailer-video').forEach((v) => {
      const m = v.dataset.kinoMuted !== '0';
      v.defaultMuted = m;
      v.muted = m;
      if (m) v.setAttribute('muted', ''); else v.removeAttribute('muted');
      if (v.dataset.kinoWantPlay === '1') {
        v.play().catch(() => {});
      }
    });
    if (window.__kinoHcSchedule) { window.__kinoHcSchedule(); }
  };
  window.__kinoSyncTrailer = (id, wantPlay, muted) => {
    const v = document.getElementById(id);
    if (!v) return;
    v.dataset.kinoWantPlay = wantPlay ? '1' : '0';
    v.dataset.kinoMuted = muted ? '1' : '0';
    v.defaultMuted = !!muted;
    v.muted = !!muted;
    if (muted) v.setAttribute('muted', ''); else v.removeAttribute('muted');
    if (wantPlay && !document.hidden) {
      v.play().catch(() => {});
    } else {
      v.pause();
    }
  };
  window.__kinoGuardTrailerPlaying = (id, wantPlay, muted) => {
    const v = document.getElementById(id);
    if (!v) return;
    v.dataset.kinoWantPlay = wantPlay ? '1' : '0';
    v.dataset.kinoMuted = muted ? '1' : '0';
    v.defaultMuted = !!muted;
    v.muted = !!muted;
    if (muted) v.setAttribute('muted', ''); else v.removeAttribute('muted');
    if (!wantPlay || document.hidden) {
      v.pause();
    }
  };
  const onVis = () => {
    if (document.hidden) window.__kinoPauseTrailers();
    else window.__kinoResumeTrailers();
  };
  document.addEventListener('visibilitychange', onVis);
  window.addEventListener('pagehide', window.__kinoPauseTrailers);
  document.addEventListener('freeze', window.__kinoPauseTrailers);
}
"#;

fn install_trailer_lifecycle() {
    let js = format!("{TRAILER_LIFECYCLE_JS} return 0;");
    spawn(async move {
        let _ = document::eval(&js).await;
    });
}

fn sync_trailer_video(video_id: &str, want_play: bool, muted: bool) {
    let wp = if want_play { "true" } else { "false" };
    let mu = if muted { "true" } else { "false" };
    let js = format!("{TRAILER_LIFECYCLE_JS} window.__kinoSyncTrailer('{video_id}', {wp}, {mu}); return 0;");
    spawn(async move {
        let _ = document::eval(&js).await;
    });
}

fn guard_trailer_playing(video_id: &str, want_play: bool, muted: bool) {
    let wp = if want_play { "true" } else { "false" };
    let mu = if muted { "true" } else { "false" };
    let js = format!("{TRAILER_LIFECYCLE_JS} window.__kinoGuardTrailerPlaying('{video_id}', {wp}, {mu}); return 0;");
    spawn(async move {
        let _ = document::eval(&js).await;
    });
}

#[component]
fn HomeCarousel(
    release_alerts: Vec<ReleaseAlert>,
    want_items: Vec<TitleSummary>,
    #[props(default)] trailer_keys: std::collections::HashMap<(MediaKind, i64), Option<String>>,
    #[props(default)] on_need_trailer: Option<EventHandler<(MediaKind, i64)>>,
    on_open: EventHandler<TitleSummary>,
    on_play_alert: Option<EventHandler<ReleaseAlert>>,
) -> Element {
    let slides = build_carousel_slides(&release_alerts, &want_items);
    let len = slides.len();
    let mut active_idx = use_signal(|| 0usize);
    let mut anim_phase = use_signal(|| 0u64);
    let mut muted = use_signal(|| true);
    let mut video_ready = use_signal(|| false);
    // Non-reactive gesture state: never triggers a re-render mid-tap or eats the next click.
    let pointer_x = use_hook(|| std::rc::Rc::new(std::cell::Cell::new(None::<f64>)));
    let swiped = use_hook(|| std::rc::Rc::new(std::cell::Cell::new(false)));
    let px_down = pointer_x.clone();
    let sw_down = swiped.clone();
    let px_up = pointer_x.clone();
    let sw_up = swiped.clone();
    let sw_media = swiped.clone();
    let sw_body = swiped.clone();
    let sw_reset = swiped.clone();

    let cur_idx = if len == 0 { 0 } else { active_idx() % len };
    let phase = anim_phase();
    let slide_key = slides.get(cur_idx).map(|s| match s {
        CarouselSlide::Alert(a) => (a.kind, a.tmdb_id),
        CarouselSlide::Want(t) => (t.kind, t.tmdb_id),
    });
    let active_trailer: Option<String> = slide_key
        .and_then(|k| trailer_keys.get(&k))
        .and_then(|v| v.clone())
        .filter(|k| kino_core::is_valid_youtube_key(k));
    let needs_fetch = slide_key.is_some_and(|k| !trailer_keys.contains_key(&k));
    use_effect(use_reactive!(|slide_key, needs_fetch| {
        if needs_fetch {
            if let (Some(k), Some(cb)) = (slide_key, on_need_trailer) {
                cb.call(k);
            }
        }
    }));

    // Install visibility/background pause lifecycle once.
    use_effect(|| {
        install_trailer_lifecycle();
    });

    // Reset swipe guard/video state and schedule a single cleared 18s auto-advance timer.
    let active_trailer_for_fx = active_trailer.clone();
    use_effect(use_reactive!(|cur_idx, phase, len, active_trailer_for_fx| {
        sw_reset.set(false);
        video_ready.set(false);
        let _ = (cur_idx, phase);
        if active_trailer_for_fx.is_some() {
            sync_trailer_video("hc-trailer-video", true, *muted.peek());
        }
        if len <= 1 {
            spawn(async move {
                let _ = document::eval("window.__kinoHcSchedule = null; if (window.__kinoHcTimer) { clearTimeout(window.__kinoHcTimer); window.__kinoHcTimer = null; } return 0;").await;
            });
            return;
        }
        spawn(async move {
            let _ = document::eval(
                r#"
                window.__kinoHcSchedule = () => {
                  if (window.__kinoHcTimer) { clearTimeout(window.__kinoHcTimer); window.__kinoHcTimer = null; }
                  if (document.hidden) return;
                  const btn = document.getElementById('hc-auto-next');
                  if (!btn) { window.__kinoHcSchedule = null; return; }
                  const bar = document.getElementById('hc-rail-fill');
                  if (bar) {
                    bar.style.animation = 'none';
                    void bar.offsetWidth;
                    bar.style.animation = '';
                  }
                  window.__kinoHcTimer = setTimeout(() => {
                    window.__kinoHcTimer = null;
                    if (document.hidden) return;
                    const nextBtn = document.getElementById('hc-auto-next');
                    if (nextBtn) nextBtn.click();
                  }, 18000);
                };
                window.__kinoHcSchedule();
                return 0;
                "#,
            )
            .await;
        });
    }));

    if len == 0 {
        return rsx! {};
    }

    let slide = slides[cur_idx].clone();
    let (badge_cls, badge_txt, bg, title_txt, meta_txt, cta_txt) = match &slide {
        CarouselSlide::Alert(a) => {
            let prefix = if a.is_early {
                "В качестве"
            } else {
                "Новая серия"
            };
            let badge = if !a.badge.trim().is_empty() {
                a.badge.clone()
            } else if a.kind == MediaKind::Tv && a.season > 0 && a.episode > 0 {
                format!("{prefix} · {}", episode_code(a.season, a.episode))
            } else if a.is_early {
                "В хорошем качестве".to_owned()
            } else {
                "Новый релиз".to_owned()
            };
            let cls = if a.is_early { "ra-badge early" } else { "ra-badge" };
            let bg = match a.title.as_ref() {
                Some(t) => backdrop_style(t),
                None => format!("background-image: {}", fallback_bg(a.tmdb_id)),
            };
            let title = a
                .title
                .as_ref()
                .map(|t| t.title.clone())
                .unwrap_or_else(|| kind_label(a.kind).to_owned());
            let mut m = vec![kind_label(a.kind).to_owned()];
            if let Some(t) = a.title.as_ref() {
                if let Some(y) = t.year {
                    m.push(y.to_string());
                }
                if let Some(r) = rating(t) {
                    m.push(format!("★ {r}"));
                }
            }
            let meta = if m.len() > 1 {
                m.join(" · ")
            } else {
                a.release_meta.clone().unwrap_or_else(|| kind_label(a.kind).to_owned())
            };
            let cta = if a.kind == MediaKind::Tv && a.season > 0 && a.episode > 0 {
                format!("Смотреть {}", episode_code(a.season, a.episode))
            } else {
                "Смотреть".to_owned()
            };
            (cls, badge, bg, title, meta, cta)
        }
        CarouselSlide::Want(t) => {
            let mut m = vec![kind_label(t.kind).to_owned()];
            if let Some(y) = t.year {
                m.push(y.to_string());
            }
            if let Some(r) = rating(t) {
                m.push(format!("★ {r}"));
            }
            (
                "ra-badge want",
                "Хочу посмотреть".to_owned(),
                backdrop_style(t),
                t.title.clone(),
                m.join(" · "),
                "Смотреть".to_owned(),
            )
        }
    };

    let slide_open = slide.clone();
    let slide_btn = slide.clone();

    let open_slide = move |sl: CarouselSlide| match sl {
        CarouselSlide::Alert(a) => {
            if let Some(cb) = on_play_alert {
                cb.call(a);
            } else if let Some(t) = a.title {
                on_open.call(t);
            }
        }
        CarouselSlide::Want(t) => on_open.call(t),
    };

    rsx! {
        div {
            class: "home-carousel",
            onpointerdown: move |e: Event<PointerData>| {
                sw_down.set(false);
                px_down.set(Some(e.client_coordinates().x));
            },
            onpointerup: move |e: Event<PointerData>| {
                if let Some(start_x) = px_up.take() {
                    let dx = e.client_coordinates().x - start_x;
                    if len > 1 && dx.abs() > 42.0 {
                        sw_up.set(true);
                        let next = if dx < 0.0 {
                            (cur_idx + 1) % len
                        } else {
                            (cur_idx + len - 1) % len
                        };
                        active_idx.set(next);
                        let next_phase = anim_phase.peek().wrapping_add(1);
                        anim_phase.set(next_phase);
                    }
                }
            },
            button {
                id: "hc-auto-next",
                class: "hc-hidden-next",
                r#type: "button",
                "aria-hidden": "true",
                tabindex: "-1",
                onclick: move |_| {
                    if len > 1 {
                        let next_idx = active_idx.peek().wrapping_add(1) % len;
                        let next_phase = anim_phase.peek().wrapping_add(1);
                        active_idx.set(next_idx);
                        anim_phase.set(next_phase);
                    }
                },
            }
            div {
                class: "hc-media",
                onclick: move |_| {
                    if sw_media.replace(false) {
                        return;
                    }
                    open_slide(slide_open.clone());
                },
                if let Some(ref yt_key) = active_trailer {
                    video {
                        key: "hc-vid-{yt_key}",
                        id: "hc-trailer-video",
                        class: "trailer-video",
                        src: "{kino_core::trailer_url(yt_key)}",
                        muted: muted(),
                        r#loop: true,
                        playsinline: true,
                        preload: "auto",
                        "data-kino-want-play": "1",
                        "data-kino-muted": if muted() { "1" } else { "0" },
                        onloadedmetadata: move |_| sync_trailer_video("hc-trailer-video", true, *muted.peek()),
                        oncanplay: move |_| sync_trailer_video("hc-trailer-video", true, *muted.peek()),
                        onplaying: move |_| {
                            guard_trailer_playing("hc-trailer-video", true, *muted.peek());
                            video_ready.set(true);
                        },
                        onpause: move |_| video_ready.set(false),
                        onerror: move |_| video_ready.set(false),
                    }
                }
                div {
                    key: "hc-art-{cur_idx}",
                    class: if video_ready() { "hc-art is-playing is-video-ready" } else { "hc-art is-playing" },
                    style: "{bg}",
                }
                div { class: "hc-scrim" }
                div { class: "hc-top-row",
                    span { class: "{badge_cls}",
                        span { class: "ra-dot" }
                        span { "{badge_txt}" }
                    }
                }
                if video_ready() {
                    button {
                        class: "hc-mute-btn",
                        r#type: "button",
                        "aria-label": if muted() { "Включить звук" } else { "Выключить звук" },
                        onclick: move |e: Event<MouseData>| {
                            e.stop_propagation();
                            let next_muted = !*muted.peek();
                            muted.set(next_muted);
                            sync_trailer_video("hc-trailer-video", true, next_muted);
                        },
                        Icon { svg: if muted() { icons::VOL_MUTE } else { icons::VOL }, class: "ic sm" }
                    }
                }
            }
            // Dedicated pure-CSS timeline rail strictly BETWEEN media frame and text (zero overlap).
            div { class: "hc-rail",
                div {
                    id: "hc-rail-fill",
                    class: if len <= 1 {
                        "hc-rail-fill"
                    } else if phase % 2 == 0 {
                        "hc-rail-fill is-auto-a"
                    } else {
                        "hc-rail-fill is-auto-b"
                    },
                }
            }
            div {
                class: "hc-body",
                onclick: move |_| {
                    if sw_body.replace(false) {
                        return;
                    }
                    open_slide(slide_btn.clone());
                },
                div { class: "hc-title", "{title_txt}" }
                div { class: "hc-meta", "{meta_txt}" }
                div { class: "hc-foot",
                    button {
                        class: "hc-cta",
                        r#type: "button",
                        onclick: move |e: Event<MouseData>| {
                            e.stop_propagation();
                            open_slide(slide.clone());
                        },
                        Icon { svg: icons::PLAY, class: "ic xs" }
                        span { "{cta_txt}" }
                    }
                    if len > 1 {
                        div { class: "hc-dots",
                            for i in 0..len {
                                button {
                                    key: "hc-dot-{i}",
                                    class: if i == cur_idx { "hc-dot active" } else { "hc-dot" },
                                    r#type: "button",
                                    "aria-label": "Карточка {i + 1}",
                                    onclick: move |e: Event<MouseData>| {
                                        e.stop_propagation();
                                        active_idx.set(i);
                                        let next_phase = anim_phase.peek().wrapping_add(1);
                                        anim_phase.set(next_phase);
                                    },
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
pub fn HomeView(
    feed: Option<HomeFeed>,
    continue_items: Vec<ContinueItem>,
    #[props(default)] release_alerts: Vec<ReleaseAlert>,
    #[props(default)] watch_parties: Vec<WatchParty>,
    #[props(default)] want_items: Vec<TitleSummary>,
    #[props(default)] trailer_keys: std::collections::HashMap<(MediaKind, i64), Option<String>>,
    #[props(default)] on_need_trailer: Option<EventHandler<(MediaKind, i64)>>,
    #[props(default)] catalog_loading: bool,
    #[props(default)] hide_error: bool,
    #[props(default = "for_you".to_owned())] active_category: String,
    #[props(default)] loading_row_pages: Vec<String>,
    #[props(default)] loading_more_rows: bool,
    #[props(default)] more_rows_error: bool,
    on_open: EventHandler<TitleSummary>,
    on_play: EventHandler<ContinueItem>,
    on_drop: EventHandler<ContinueItem>,
    #[props(default)] on_join_party: Option<EventHandler<WatchParty>>,
    #[props(default)] on_play_alert: Option<EventHandler<ReleaseAlert>>,
    #[props(default)] on_dismiss_alert: Option<EventHandler<ReleaseAlert>>,
    #[props(default)] on_open_title: Option<EventHandler<(MediaKind, i64)>>,
    #[props(default)] on_category: Option<EventHandler<String>>,
    #[props(default)] on_load_more_items: Option<EventHandler<String>>,
    #[props(default)] on_open_shelf: Option<EventHandler<(String, String, Option<String>)>>,
    #[props(default)] on_load_more_rows: Option<EventHandler<()>>,
    #[props(default)] row_scrolls: std::collections::HashMap<String, f64>,
    #[props(default)] on_row_scroll: Option<EventHandler<(String, f64)>>,
    #[props(default)] initial_cats_scroll: f64,
    #[props(default)] on_cats_scroll: Option<EventHandler<f64>>,
) -> Element {
    let alert_keys: std::collections::HashSet<(MediaKind, i64)> =
        release_alerts.iter().map(|a| (a.kind, a.tmdb_id)).collect();
    let merged_continue: Vec<ContinueItem> = continue_items
        .into_iter()
        .filter(|c| !alert_keys.contains(&(c.last.kind, c.last.tmdb_id)))
        .collect();
    let cont_len = release_alerts.len() + merged_continue.len();
    let mut cats_restored = use_signal(|| false);
    let total_loaded = feed.as_ref().map_or(0, |f| {
        f.rows
            .iter()
            .filter(|r| {
                r.loaded && (active_category == "for_you" || r.categories.iter().any(|c| c == &active_category))
            })
            .count()
    });
    let mut row_limit = use_signal(|| 3usize);
    let mut expanding = use_signal(|| false);
    use_effect(use_reactive!(|total_loaded| {
        let cur = row_limit();
        if total_loaded > cur && !*expanding.peek() {
            expanding.set(true);
            spawn(async move {
                let _ = document::eval("await new Promise(r => requestAnimationFrame(() => r())); return 0;").await;
                row_limit.set(cur + 2);
                expanding.set(false);
            });
        }
    }));
    let cont_scroll = row_scrolls.get("__continue__").copied().unwrap_or(0.0);
    let on_cont_scroll = on_row_scroll.map(|cb| {
        Callback::new(move |left: f64| {
            cb.call(("__continue__".to_owned(), left));
        })
    });
    let cats_for_bar = feed.as_ref().map(|f| f.categories.clone()).unwrap_or_default();
    let alerts_for_carousel = release_alerts.clone();
    rsx! {
        if cats_for_bar.len() > 1 {
            div { class: "home-cats-sticky",
                div {
                    class: "chips home-cats",
                    onmounted: move |e| {
                        if !*cats_restored.peek() && initial_cats_scroll > 1.0 {
                            cats_restored.set(true);
                            let data = e.data();
                            let x = initial_cats_scroll;
                            spawn(async move {
                                let _ = data.scroll(PixelsVector2D::new(x, 0.0), ScrollBehavior::Instant).await;
                            });
                        }
                    },
                    onscroll: move |e| {
                        if let Some(cb) = on_cats_scroll {
                            cb.call(e.scroll_left());
                        }
                    },
                    for cat in cats_for_bar {
                        {
                            let cid = cat.id.clone();
                            rsx! {
                                button {
                                    key: "{cat.id}",
                                    class: if active_category == cat.id { "chip active" } else { "chip" },
                                    onclick: move |_| {
                                        if let Some(cb) = on_category {
                                            cb.call(cid.clone());
                                        }
                                    },
                                    "{cat.label}"
                                }
                            }
                        }
                    }
                }
            }
        }
        if feed.as_ref().is_some_and(|f| f.demo) {
            p { class: "demo-note", "Демо-каталог: без ключа TMDB показываются встроенные примеры без постеров." }
        }
        HomeCarousel {
            release_alerts: alerts_for_carousel,
            want_items,
            trailer_keys,
            on_need_trailer,
            on_open,
            on_play_alert,
        }
        if cont_len > 0 || hide_error {
            section { class: "section continue-section",
                div { class: "sec-head",
                    h2 { "Продолжить просмотр" }
                }
                if hide_error {
                    p { role: "status", "Не удалось убрать карточку. Попробуйте ещё раз." }
                }
                ScrollRow {
                    row_class: "row".to_owned(),
                    items_len: cont_len,
                    initial_scroll_left: cont_scroll,
                    on_scroll_left: on_cont_scroll,
                    for alert in release_alerts {
                        ReleaseAlertCard {
                            key: "ra-{alert.kind.as_str()}-{alert.tmdb_id}-{alert.season}-{alert.episode}",
                            alert,
                            on_play: move |a: ReleaseAlert| {
                                if let Some(cb) = on_play_alert {
                                    cb.call(a);
                                }
                            },
                            on_open: on_open_title,
                            on_dismiss: move |a: ReleaseAlert| {
                                if let Some(cb) = on_dismiss_alert {
                                    cb.call(a);
                                }
                            },
                        }
                    }
                    for item in merged_continue {
                        ContinueCard {
                            key: "{item.last.kind.as_str()}{item.last.tmdb_id}",
                            item,
                            on_play,
                            on_drop,
                            on_open: on_open_title,
                        }
                    }
                }
            }
        }
        if !watch_parties.is_empty() {
            if let Some(join_cb) = on_join_party {
                section { class: "section live-rooms-section",
                    div { class: "sec-head",
                        h2 {
                            span { class: "live-dot" }
                            "Сейчас в эфире"
                        }
                    }
                    div { class: "watch-party-list",
                        for party in watch_parties {
                            WatchPartyCard {
                                key: "{party.target.room_id}",
                                party,
                                on_join: join_cb,
                            }
                        }
                    }
                }
            }
        }
        match feed {
            None => rsx! {
                ShelfSkeleton {}
                ShelfSkeleton {}
            },
            Some(feed) => {
                let matching: Vec<_> = feed
                    .rows
                    .into_iter()
                    .filter(|r| active_category == "for_you" || r.categories.iter().any(|c| c == &active_category))
                    .collect();
                let mut loaded_rows = Vec::new();
                let mut hidden_titles = Vec::new();
                let mut hidden_count = 0usize;
                for r in matching {
                    if r.loaded {
                        loaded_rows.push(r);
                    } else {
                        if hidden_titles.len() < 3 {
                            hidden_titles.push(r.title.clone());
                        }
                        hidden_count += 1;
                    }
                }
                let hint = if hidden_titles.is_empty() {
                    String::new()
                } else {
                    format!("Дальше: {}…", hidden_titles.join(" · "))
                };
                rsx! {
                    if loaded_rows.is_empty() && hidden_count > 0 {
                        ShelfSkeleton {}
                        ShelfSkeleton {}
                    }
                    for row in loaded_rows.into_iter().take(row_limit()) {
                        {
                            let row_loading = loading_row_pages.iter().any(|id| id == &row.id);
                            let row_init_scroll = row_scrolls.get(&row.id).copied().unwrap_or(0.0);
                            let sid_scroll = row.id.clone();
                            let on_scroll_row = on_row_scroll.map(|cb| {
                                Callback::new(move |left: f64| {
                                    cb.call((sid_scroll.clone(), left));
                                })
                            });
                            rsx! {
                                PosterRow {
                                    key: "{row.id}-{row.title}",
                                    shelf_id: row.id,
                                    title: row.title,
                                    subtitle: row.subtitle,
                                    items: row.items,
                                    has_more: row.has_more,
                                    loading_more: row_loading,
                                    on_open,
                                    on_load_more_shelf: on_load_more_items,
                                    on_open_shelf,
                                    initial_scroll_left: row_init_scroll,
                                    on_scroll_left: on_scroll_row,
                                }
                            }
                        }
                    }
                    if catalog_loading {
                        ShelfSkeleton {}
                    }
                    if hidden_count > 0 {
                        div { class: "home-more",
                            if more_rows_error {
                                p { role: "status", "Не удалось загрузить подборки. Попробуйте ещё раз." }
                            }
                            if !hint.is_empty() {
                                p { class: "muted small", "{hint}" }
                            }
                            if let Some(cb) = on_load_more_rows {
                                button {
                                    class: "btn glass",
                                    disabled: loading_more_rows,
                                    onclick: move |_| cb.call(()),
                                    if loading_more_rows {
                                        "Загружаем подборки…"
                                    } else {
                                        "Показать ещё подборки ({hidden_count})"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

#[component]
pub fn ShelfView(
    title: String,
    #[props(default)] subtitle: Option<String>,
    items: Vec<TitleSummary>,
    has_more: bool,
    loading: bool,
    on_open: EventHandler<TitleSummary>,
    on_load_more: EventHandler<()>,
) -> Element {
    rsx! {
        section { class: "section",
            h2 { "{title}" }
            if let Some(sub) = subtitle {
                p { class: "muted small", "{sub}" }
            }
            if items.is_empty() && loading {
                GridSkeleton {}
            } else if items.is_empty() {
                p { class: "muted", "В этой подборке пока нет новых тайтлов." }
            } else {
                div { class: "grid",
                    for item in items {
                        PosterCard { key: "{item.kind.as_str()}{item.tmdb_id}", item, on_open }
                    }
                }
                if has_more {
                    div { class: "home-more",
                        button {
                            class: "btn glass",
                            disabled: loading,
                            onclick: move |_| on_load_more.call(()),
                            if loading { "Загружаем…" } else { "Показать ещё" }
                        }
                    }
                }
            }
        }
    }
}

#[component]
pub fn SearchView(
    results: Option<SearchResults>,
    on_open: EventHandler<TitleSummary>,
    #[props(default)] initial_kind: MyKindFilter,
    #[props(default)] on_kind_change: Option<EventHandler<MyKindFilter>>,
) -> Element {
    let mut kind = use_signal(|| initial_kind);
    let mut set_kind = move |next: MyKindFilter| {
        kind.set(next);
        if let Some(cb) = on_kind_change {
            cb.call(next);
        }
    };
    rsx! {
        section { class: "section search-section",
            match results {
                None => rsx! {
                    div { class: "empty-hint",
                        Icon { svg: icons::SEARCH, class: "ic lg muted" }
                        p { class: "muted", "Введите название фильма или сериала — по-русски или в оригинале." }
                    }
                },
                Some(r) if r.items.is_empty() => rsx! {
                    p { class: "muted", "По запросу «{r.query}» ничего не нашлось." }
                },
                Some(r) => {
                    let total = r.items.len();
                    let movies = r.items.iter().filter(|i| i.kind == MediaKind::Movie).count();
                    let tv = r.items.iter().filter(|i| i.kind == MediaKind::Tv).count();
                    let active = match kind() {
                        MyKindFilter::Movie if movies == 0 => MyKindFilter::All,
                        MyKindFilter::Tv if tv == 0 => MyKindFilter::All,
                        other => other,
                    };
                    let shown: Vec<TitleSummary> = r
                        .items
                        .into_iter()
                        .filter(|i| active.matches(i.kind))
                        .collect();
                    rsx! {
                        div { class: "chips search-filters",
                            button {
                                class: if active == MyKindFilter::All { "chip active" } else { "chip" },
                                onclick: move |_| set_kind(MyKindFilter::All),
                                "Все · {total}"
                            }
                            if movies > 0 {
                                button {
                                    class: if active == MyKindFilter::Movie { "chip active" } else { "chip" },
                                    onclick: move |_| set_kind(MyKindFilter::Movie),
                                    "Фильмы · {movies}"
                                }
                            }
                            if tv > 0 {
                                button {
                                    class: if active == MyKindFilter::Tv { "chip active" } else { "chip" },
                                    onclick: move |_| set_kind(MyKindFilter::Tv),
                                    "Сериалы · {tv}"
                                }
                            }
                        }
                        if shown.is_empty() {
                            p { class: "muted", "В этой категории ничего не нашлось." }
                        } else {
                            div { class: "grid",
                                for item in shown {
                                    PosterCard { key: "{item.kind.as_str()}{item.tmdb_id}", item, on_open }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// What the main button on a title page does.
#[derive(Debug, Clone, PartialEq)]
pub struct PlayTarget {
    pub season: i32,
    pub episode: i32,
    /// Resume position, 0 to start from the beginning.
    pub position_sec: f64,
}

fn first_regular_season(details: &TitleDetails) -> i32 {
    details
        .seasons
        .iter()
        .map(|s| s.number)
        .filter(|n| *n > 0)
        .min()
        .unwrap_or(1)
}

fn next_play_episode(details: &TitleDetails, season: i32, episode: i32) -> Option<(i32, i32)> {
    if details.seasons.is_empty() {
        return Some((season, episode + 1));
    }
    let cur = details.seasons.iter().find(|s| s.number == season)?;
    let next = if episode < cur.episode_count {
        (season, episode + 1)
    } else {
        let next_s = details
            .seasons
            .iter()
            .filter(|s| s.number > season.max(0) && s.episode_count > 0)
            .min_by_key(|s| s.number)?;
        (next_s.number, 1)
    };
    match details.last_episode.filter(|(s, _)| *s > 0) {
        Some(last) if next > last => None,
        _ => Some(next),
    }
}

/// The main button: resume where the user stopped, the next episode, or start.
pub fn play_target(details: &TitleDetails, progress: &[Progress]) -> (PlayTarget, String) {
    let last = progress.iter().max_by_key(|p| p.updated_at);
    match (details.summary.kind, last) {
        (MediaKind::Movie, Some(p)) if !p.finished => (
            PlayTarget {
                season: 0,
                episode: 0,
                position_sec: p.position_sec,
            },
            format!("Продолжить с {}", clock(p.position_sec)),
        ),
        (MediaKind::Movie, _) => (
            PlayTarget {
                season: 0,
                episode: 0,
                position_sec: 0.0,
            },
            "Смотреть".into(),
        ),
        (MediaKind::Tv, Some(p)) if !p.finished => (
            PlayTarget {
                season: p.season,
                episode: p.episode,
                position_sec: p.position_sec,
            },
            format!(
                "Продолжить {} с {}",
                episode_code(p.season, p.episode),
                clock(p.position_sec)
            ),
        ),
        (MediaKind::Tv, Some(p)) => {
            let (season, episode) =
                next_play_episode(details, p.season, p.episode).unwrap_or((first_regular_season(details), 1));
            (
                PlayTarget {
                    season,
                    episode,
                    position_sec: 0.0,
                },
                format!("Смотреть {}", episode_code(season, episode)),
            )
        }
        (MediaKind::Tv, None) => {
            let first = first_regular_season(details);
            (
                PlayTarget {
                    season: first,
                    episode: 1,
                    position_sec: 0.0,
                },
                format!("Смотреть {}", episode_code(first, 1)),
            )
        }
    }
}

fn rewatch_targets(episode_ratings: &[EpisodeRating], mode: RewatchMode) -> Vec<(i32, i32)> {
    let mut eps: Vec<(i32, i32)> = episode_ratings
        .iter()
        .filter(|e| e.season > 0 && mode.matches(Some(e.rating)))
        .map(|e| (e.season, e.episode))
        .collect();
    eps.sort_unstable();
    eps.dedup();
    eps
}

#[derive(Clone, PartialEq)]
pub struct EpisodeEditNotice {
    pub episode: Option<i32>,
    pub message: &'static str,
    pub retry: EventHandler<()>,
}

#[component]
pub fn TitleView(
    details: TitleDetails,
    /// The season whose episodes are listed (series only).
    season: Option<Season>,
    #[props(default)] selected_season: Option<i32>,
    #[props(default)] season_failed: bool,
    #[props(default)] on_retry_season: Option<EventHandler<()>>,
    #[props(default)] edit_notices: Vec<EpisodeEditNotice>,
    progress: Vec<Progress>,
    status: Option<TitleStatus>,
    #[props(default)] completed_movie_views: i32,
    #[props(default)] viewings: Vec<kino_core::Viewing>,
    /// The user's own 1–5 rating.
    my_rating: Option<i16>,
    /// Effective 1–5 rating (e.g. derived bottom-up average once ≥80% is rated).
    #[props(default)]
    effective_rating: Option<f32>,
    #[props(default)] season_ratings: Vec<SeasonRating>,
    #[props(default)] episode_ratings: Vec<EpisodeRating>,
    #[props(default)] peers: Vec<PeerBadge>,
    #[props(default)] today_ymd: String,
    /// The remembered release for the season about to play, e.g. "LostFilm · 1080p".
    /// "Смотреть" uses it without asking; `None` means the picker opens.
    release_label: Option<String>,
    /// Label of the active release for the currently selected season tab (series only).
    #[props(default)]
    season_release_label: Option<String>,
    /// Active/ready server downloads for this title.
    #[props(default)]
    title_downloads: Vec<PreloadItem>,
    on_play: EventHandler<PlayTarget>,
    #[props(default)] on_play_rewatch: Option<EventHandler<(PlayTarget, RewatchMode)>>,
    on_change_release: EventHandler<PlayTarget>,
    #[props(default)] on_change_season_release: Option<EventHandler<i32>>,
    #[props(default)] on_change_episode_release: Option<EventHandler<PlayTarget>>,
    #[props(default)] on_download_episode: Option<EventHandler<PlayTarget>>,
    #[props(default)] on_cancel_episode_download: Option<EventHandler<(i64, i32, i32)>>,
    #[props(default)] downloading_episode: Option<(i32, i32)>,
    on_status: EventHandler<Option<TitleStatus>>,
    on_rate: EventHandler<Option<i16>>,
    #[props(default)] on_rate_season: Option<EventHandler<(i32, Option<i16>)>>,
    #[props(default)] on_rate_episode: Option<EventHandler<(i32, i32, Option<i16>)>>,
    /// Mark episodes watched (`true`) or not: `(season, episodes, watched)`.
    on_mark: EventHandler<(i32, Vec<i32>, bool)>,
    on_season: EventHandler<i32>,
    #[props(default)] on_external: Option<EventHandler<String>>,
    #[props(default)] parties: Vec<WatchParty>,
    #[props(default)] on_join_party: Option<EventHandler<WatchParty>>,
) -> Element {
    let mut rewatch_open = use_signal(|| false);
    let mut overview_expanded = use_signal(|| false);
    let mut trailer_muted = use_signal(|| true);
    let mut trailer_playing = use_signal(|| true);
    let mut title_video_ready = use_signal(|| false);
    let tip = use_tip();
    let s = &details.summary;
    let is_series = s.kind == MediaKind::Tv;
    let sticky_title = s.title.clone();
    let has_seasons_section = is_series && (season.is_some() || !details.seasons.is_empty());

    // Lightweight scroll spy for the sticky "О сериале / Сезоны" bar on mobile series pages.
    use_effect(use_reactive!(|has_seasons_section| {
        if !has_seasons_section {
            return;
        }
        spawn(async move {
            let _ = document::eval(
                r#"
                if (window.__kinoSeriesScrollCleanup) { window.__kinoSeriesScrollCleanup(); }
                const onScroll = () => {
                  const bar = document.getElementById('series-sticky-tabs');
                  const anchor = document.getElementById('series-seasons-anchor');
                  if (!bar) return;
                  const stuck = window.scrollY > 180;
                  bar.classList.toggle('is-stuck', stuck);
                  if (anchor) {
                    const top = anchor.getBoundingClientRect().top;
                    const inSeasons = top <= 120;
                    bar.classList.toggle('in-seasons', inSeasons);
                  }
                };
                window.addEventListener('scroll', onScroll, { passive: true });
                onScroll();
                window.__kinoSeriesScrollCleanup = () => window.removeEventListener('scroll', onScroll);
                return 0;
                "#,
            )
            .await;
        });
    }));
    let movie_views_label = (s.kind == MediaKind::Movie && completed_movie_views > 0).then(|| {
        if status == Some(TitleStatus::Watching) {
            format!("{}-й просмотр", i64::from(completed_movie_views) + 1)
        } else if completed_movie_views > 1 {
            format!("Просмотрено ×{completed_movie_views}")
        } else {
            "Просмотрено 1 раз".to_owned()
        }
    });
    let (target, play_label) = play_target(&details, &progress);
    let current = progress
        .iter()
        .max_by_key(|p| p.updated_at)
        .map(|p| (p.season, p.episode));
    let is_unreleased =
        status == Some(TitleStatus::WaitingRelease) || (!today_ymd.is_empty() && details.is_unreleased(&today_ymd));
    let selectable_statuses = TitleStatus::selectable_for(s.kind, is_unreleased);
    let fav5 = rewatch_targets(&episode_ratings, RewatchMode::Only5);
    let fav4 = rewatch_targets(&episode_ratings, RewatchMode::FourPlus);
    let has_rewatch_modes = s.kind == MediaKind::Tv && !fav4.is_empty() && on_play_rewatch.is_some();
    let mut meta: Vec<String> = Vec::new();
    if let Some(y) = s.year {
        meta.push(y.to_string());
    }
    if !details.genres.is_empty() {
        meta.push(details.genres.join(", "));
    }
    match (s.kind, details.runtime_min) {
        (MediaKind::Movie, Some(m)) => {
            if m >= 60 {
                meta.push(format!("{} ч {} мин", m / 60, m % 60));
            } else {
                meta.push(format!("{m} мин"));
            }
        }
        (MediaKind::Tv, _) => {
            let n = details.seasons.iter().filter(|s| s.number > 0).count();
            if n > 0 {
                meta.push(format!("{n} {}", plural(n, "сезон", "сезона", "сезонов")));
            }
        }
        _ => {}
    }
    if is_unreleased {
        if let Some(d) = details.release_date.as_deref().filter(|d| !d.is_empty()) {
            meta.push(format!("Премьера {}", ru_date(d)));
        }
    }
    if status == Some(TitleStatus::WaitingEpisode) {
        if let Some(ne) = &details.next_episode {
            let when = ne.air_date.as_deref().map(ru_date);
            match when {
                Some(d) if !d.is_empty() => {
                    meta.push(format!("Новая серия {} · {d}", episode_code(ne.season, ne.episode),))
                }
                _ => meta.push(format!("Новая серия {}", episode_code(ne.season, ne.episode))),
            }
        }
    }
    let rate = rating(s);
    // Active resume progress for the inset bar inside the Play CTA button.
    let cta_pct: Option<f64> = progress
        .iter()
        .find(|p| {
            !p.finished
                && p.duration_sec > 0.0
                && p.position_sec > 0.0
                && (s.kind == MediaKind::Movie || (p.season == target.season && p.episode == target.episode))
        })
        .map(percent);
    // Overall poster progress: for series — watched episodes across regular seasons; for movies — watch %.
    let poster_progress: Option<(String, String, f64)> = match s.kind {
        MediaKind::Tv => {
            let total_eps: usize = details
                .seasons
                .iter()
                .filter(|ss| ss.number > 0)
                .map(|ss| ss.episode_count.max(0) as usize)
                .sum();
            let done_eps = progress.iter().filter(|p| p.season > 0 && p.finished).count();
            if total_eps > 0 && (done_eps > 0 || !progress.is_empty()) {
                let pct = (done_eps as f64 / total_eps as f64 * 100.0).clamp(0.0, 100.0);
                Some(("Сериал".to_owned(), format!("{done_eps} / {total_eps}"), pct))
            } else {
                None
            }
        }
        MediaKind::Movie => progress
            .iter()
            .find(|p| p.kind == MediaKind::Movie && !p.finished && p.duration_sec > 0.0 && p.position_sec > 0.0)
            .map(|p| {
                let pct = percent(p);
                ("Просмотрено".to_owned(), format!("{pct:.0}%"), pct)
            }),
    };
    let show_orig = s
        .original_title
        .as_deref()
        .filter(|orig| !orig.is_empty() && !orig.eq_ignore_ascii_case(&s.title));
    let title_trailer_key = details
        .trailer_key
        .as_deref()
        .filter(|k| kino_core::is_valid_youtube_key(k))
        .map(str::to_owned);
    let key_for_reset = title_trailer_key.clone();
    use_effect(use_reactive!(|key_for_reset| {
        install_trailer_lifecycle();
        title_video_ready.set(false);
        trailer_playing.set(true);
        if key_for_reset.is_some() {
            sync_trailer_video("title-trailer-video", true, *trailer_muted.peek());
        }
    }));
    let rel_text = release_label.unwrap_or_else(|| "Выбрать раздачу".to_owned());
    let t_play = target.clone();
    let t_rel = target.clone();
    rsx! {
        if has_seasons_section {
            div { id: "series-sticky-tabs", class: "series-sticky-tabs",
                div { class: "series-sticky-title", "{sticky_title}" }
                div { class: "series-tabs-row",
                    button {
                        class: "series-tab-btn about",
                        r#type: "button",
                        onclick: move |_| {
                            spawn(async move {
                                let _ = document::eval("window.scrollTo({ top: 0, behavior: 'smooth' }); return 0;").await;
                            });
                        },
                        "О сериале"
                    }
                    button {
                        class: "series-tab-btn seasons",
                        r#type: "button",
                        onclick: move |_| {
                            spawn(async move {
                                let _ = document::eval(
                                    "const el = document.getElementById('series-seasons-anchor'); if (el) { const y = el.getBoundingClientRect().top + window.scrollY - 96; window.scrollTo({ top: Math.max(0, y), behavior: 'smooth' }); } return 0;"
                                ).await;
                            });
                        },
                        "Сезоны"
                    }
                }
            }
        }
        div { class: "title-hero",
            div {
                class: {
                    match (trailer_playing(), title_video_ready()) {
                        (true, true) => "hero-art is-trailer-preview is-playing is-video-ready",
                        (true, false) => "hero-art is-trailer-preview is-playing",
                        (false, true) => "hero-art is-trailer-preview is-video-ready",
                        (false, false) => "hero-art is-trailer-preview",
                    }
                },
                onclick: move |_| {
                    let next_playing = !*trailer_playing.peek();
                    trailer_playing.set(next_playing);
                    sync_trailer_video("title-trailer-video", next_playing, *trailer_muted.peek());
                },
                if let Some(ref yt_key) = title_trailer_key {
                    video {
                        key: "title-vid-{yt_key}",
                        id: "title-trailer-video",
                        class: "trailer-video",
                        src: "{kino_core::trailer_url(yt_key)}",
                        muted: trailer_muted(),
                        r#loop: true,
                        playsinline: true,
                        preload: "auto",
                        "data-kino-want-play": if trailer_playing() { "1" } else { "0" },
                        "data-kino-muted": if trailer_muted() { "1" } else { "0" },
                        onloadedmetadata: move |_| {
                            sync_trailer_video("title-trailer-video", *trailer_playing.peek(), *trailer_muted.peek());
                        },
                        oncanplay: move |_| {
                            sync_trailer_video("title-trailer-video", *trailer_playing.peek(), *trailer_muted.peek());
                        },
                        onplaying: move |_| {
                            let wp = *trailer_playing.peek();
                            guard_trailer_playing("title-trailer-video", wp, *trailer_muted.peek());
                            if wp {
                                title_video_ready.set(true);
                            }
                        },
                        onpause: move |_| title_video_ready.set(false),
                        onerror: move |_| title_video_ready.set(false),
                    }
                }
                div { class: "hero-bg", style: "{backdrop_style(s)}" }
                if title_video_ready() {
                    button {
                        class: "hero-trailer-mute",
                        r#type: "button",
                        "aria-label": if trailer_muted() { "Включить звук" } else { "Выключить звук" },
                        onclick: move |e: Event<MouseData>| {
                            e.stop_propagation();
                            let next_muted = !*trailer_muted.peek();
                            trailer_muted.set(next_muted);
                            sync_trailer_video("title-trailer-video", *trailer_playing.peek(), next_muted);
                        },
                        Icon { svg: if trailer_muted() { icons::VOL_MUTE } else { icons::VOL }, class: "ic sm" }
                    }
                }
            }
            // Dedicated pure-CSS timeline rail strictly between video frame and text (zero IPC, zero overlap).
            div { class: "title-trailer-rail",
                div {
                    class: if trailer_playing() { "title-rail-fill is-playing" } else { "title-rail-fill" },
                }
            }
            div { class: "title-grid",
                div { class: "title-poster",
                    if let Some(p) = &s.poster_path {
                        img { src: image_url(p, ImageSize::Poster), alt: "{s.title}" }
                    } else {
                        div { class: "placeholder", style: "background: {fallback_bg(s.tmdb_id)}", "{s.title}" }
                    }
                    if let Some((lbl, val, pct)) = poster_progress {
                        div { class: "poster-prog-wrap",
                            div { class: "poster-prog-lbl",
                                span { "{lbl}" }
                                span { "{val}" }
                            }
                            div { class: "poster-prog-track",
                                div { style: "width: {pct:.1}%" }
                            }
                        }
                    }
                }
                div { class: "title-info",
                    h1 { "{s.title}" }
                    if let Some(orig) = show_orig {
                        div { class: "orig-line", "{orig}" }
                    }
                    div { class: "meta-row",
                        if let Some(r) = rate {
                            span { class: "rate-pill",
                                Icon { svg: icons::STAR, class: "ic xs" }
                                "{r}"
                            }
                        }
                        if let Some(proj) = details.localized_status() {
                            {
                                let cls = match details.series_status.as_deref() {
                                    Some("Returning Series") => "proj-pill ongoing",
                                    Some("Ended" | "Released") => "proj-pill ended",
                                    Some("Canceled") => "proj-pill canceled",
                                    _ => "proj-pill",
                                };
                                rsx! { span { class: "{cls}", "{proj}" } }
                            }
                        }
                        if s.preloaded {
                            span {
                                class: "proj-pill ready",
                                onmounted: move |e| tip.mount(0, e.data()),
                                onmouseenter: move |_| tip.show(0, "Скачан на сервер — запускается мгновенно"),
                                onmouseleave: move |_| tip.hide(0),
                                Icon { svg: icons::DOWNLOAD, class: "ic xs" }
                                "Скачан"
                            }
                        }
                        if let Some(label) = movie_views_label {
                            ViewingBadge {
                                label,
                                dates: viewings.iter().find(|v| v.season == 0 && v.episode == 0)
                                    .map(|v| v.completed_at.clone()).unwrap_or_default(),
                            }
                        }
                        for m in meta { span { "{m}" } }
                        if let Some(id) = details.imdb_id.as_deref().filter(|id| is_valid_imdb_id(id)) {
                            {
                                let imdb_url = format!("https://www.imdb.com/title/{id}/");
                                let imdb_click_url = imdb_url.clone();
                                rsx! {
                                    a {
                                        class: "imdb-pill",
                                        href: "{imdb_url}",
                                        target: "_blank",
                                        rel: "noopener noreferrer",
                                        onclick: move |e: Event<MouseData>| {
                                            if let Some(cb) = on_external {
                                                e.prevent_default();
                                                cb.call(imdb_click_url.clone());
                                            }
                                        },
                                        "IMDb"
                                        Icon { svg: icons::EXT, class: "ic xs" }
                                    }
                                }
                            }
                        }
                    }
                    if let Some(t) = details.tagline.as_deref().filter(|t| !t.is_empty()) {
                        p { class: "tagline", "{t}" }
                    }
                    if let Some(o) = s.overview.as_deref().filter(|o| !o.is_empty()) {
                        {
                            let is_long = o.chars().count() > 80;
                            let expanded = overview_expanded();
                            let p_cls = if !is_long || expanded { "overview" } else { "overview clamped" };
                            rsx! {
                                div { class: "overview-wrap",
                                    p { class: "{p_cls}", "{o}" }
                                    if is_long {
                                        button {
                                            class: "overview-more",
                                            r#type: "button",
                                            onclick: move |_| overview_expanded.toggle(),
                                            if expanded { "Свернуть" } else { "Развернуть" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    div { class: "hero-actions",
                    div { class: "cta-row",
                        if has_rewatch_modes {
                            {
                                let t_all = t_play.clone();
                                let t_menu_all = t_play.clone();
                                let first5 = fav5.first().copied();
                                let first4 = fav4.first().copied();
                                let c5 = fav5.len();
                                let c4 = fav4.len();
                                let offer_menu_on_main =
                                    status == Some(TitleStatus::Watched) && target.position_sec == 0.0;
                                rsx! {
                                    div { class: "play-split",
                                        if rewatch_open() {
                                            div { class: "dd-backdrop", onclick: move |_| rewatch_open.set(false) }
                                        }
                                        button {
                                            class: "play-cta-card",
                                            onclick: move |_| {
                                                if offer_menu_on_main {
                                                    rewatch_open.toggle();
                                                } else if let Some(cb) = on_play_rewatch {
                                                    cb.call((t_all.clone(), RewatchMode::All));
                                                } else {
                                                    on_play.call(t_all.clone());
                                                }
                                            },
                                            div { class: "play-cta-top",
                                                Icon { svg: icons::PLAY, class: "ic sm" }
                                                span { "{play_label}" }
                                            }
                                            if let Some(pct) = cta_pct {
                                                div { class: "play-cta-inset-track",
                                                    div { style: "width: {pct:.1}%" }
                                                }
                                            }
                                        }
                                        button {
                                            class: if rewatch_open() { "play-split-toggle open" } else { "play-split-toggle" },
                                            "aria-label": "Режим запуска",
                                            "aria-expanded": "{rewatch_open()}",
                                            onmounted: move |e| tip.mount(1, e.data()),
                                            onmouseenter: move |_| tip.show(1, "Режим запуска"),
                                            onmouseleave: move |_| tip.hide(1),
                                            onmousedown: move |_| tip.hide(1),
                                            onclick: move |_| rewatch_open.toggle(),
                                            Icon { svg: icons::CHEV_D, class: "ic sm" }
                                        }
                                        if rewatch_open() {
                                            div { class: "rewatch-menu",
                                                button {
                                                    class: "st-item",
                                                    onclick: move |_| {
                                                        rewatch_open.set(false);
                                                        if let Some(cb) = on_play_rewatch {
                                                            cb.call((t_menu_all.clone(), RewatchMode::All));
                                                        }
                                                    },
                                                    span { class: "st-item-l",
                                                        Icon { svg: icons::PLAY, class: "ic xs acc" }
                                                        span { "{RewatchMode::All.label()}" }
                                                    }
                                                }
                                                if let Some((fs, fe)) = first5 {
                                                    button {
                                                        class: "st-item",
                                                        onclick: move |_| {
                                                            rewatch_open.set(false);
                                                            if let Some(cb) = on_play_rewatch {
                                                                cb.call((
                                                                    PlayTarget { season: fs, episode: fe, position_sec: 0.0 },
                                                                    RewatchMode::Only5,
                                                                ));
                                                            }
                                                        },
                                                        span { class: "st-item-l",
                                                            Icon { svg: icons::STAR, class: "ic xs" }
                                                            span { "{RewatchMode::Only5.label()}" }
                                                        }
                                                        span { class: "st-auto", "{c5}" }
                                                    }
                                                }
                                                if let Some((fs, fe)) = first4 {
                                                    button {
                                                        class: "st-item",
                                                        onclick: move |_| {
                                                            rewatch_open.set(false);
                                                            if let Some(cb) = on_play_rewatch {
                                                                cb.call((
                                                                    PlayTarget { season: fs, episode: fe, position_sec: 0.0 },
                                                                    RewatchMode::FourPlus,
                                                                ));
                                                            }
                                                        },
                                                        span { class: "st-item-l",
                                                            Icon { svg: icons::STAR, class: "ic xs" }
                                                            span { "{RewatchMode::FourPlus.label()}" }
                                                        }
                                                        span { class: "st-auto", "{c4}" }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        } else {
                            button {
                                class: "play-cta-card",
                                onclick: move |_| on_play.call(t_play.clone()),
                                div { class: "play-cta-top",
                                    Icon { svg: icons::PLAY, class: "ic sm" }
                                    span { "{play_label}" }
                                }
                                if let Some(pct) = cta_pct {
                                    div { class: "play-cta-inset-track",
                                        div { style: "width: {pct:.1}%" }
                                    }
                                }
                            }
                        }
                        button {
                            class: "rel-cta-btn",
                            onmounted: move |e| tip.mount(2, e.data()),
                            onmouseenter: move |_| tip.show(2, "Сменить раздачу"),
                            onmouseleave: move |_| tip.hide(2),
                            onmousedown: move |_| tip.hide(2),
                            onclick: move |_| on_change_release.call(t_rel.clone()),
                            span { class: "rel-cta-l",
                                Icon { svg: icons::SWAP, class: "ic sm" }
                                span { class: "rel-cta-txt", "{rel_text}" }
                            }
                            Icon { svg: icons::CHEV_R, class: "ic sm muted" }
                        }
                        if let Some(join_cb) = on_join_party {
                            for party in parties {
                                {
                                    let pos = clock(party.position_sec);
                                    let label = if party.target.kind == MediaKind::Tv {
                                        format!(
                                            "Присоединиться к {} · {} · {pos}",
                                            party.host_name,
                                            episode_code(party.season, party.episode)
                                        )
                                    } else {
                                        format!("Присоединиться к {} · {pos}", party.host_name)
                                    };
                                    let join_p = party.clone();
                                    rsx! {
                                        button {
                                            key: "{party.target.room_id}",
                                            class: "join-party-btn",
                                            r#type: "button",
                                            onclick: move |_| join_cb.call(join_p.clone()),
                                            span { class: "live-dot" }
                                            span { class: "join-party-txt", "{label}" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    {
                        let active_dls: Vec<&PreloadItem> = title_downloads
                            .iter()
                            .filter(|p| matches!(p.state, PreloadState::Queued | PreloadState::Downloading))
                            .collect();
                        if active_dls.is_empty() {
                            rsx! {}
                        } else {
                            rsx! {
                                div { class: "title-dl-note",
                                    for dl in active_dls {
                                        div { key: "tdl-{dl.id}", class: "title-dl-item",
                                            Icon { svg: icons::DOWNLOAD, class: "ic xs acc" }
                                            span { class: "muted", "На сервер качается:" }
                                            if s.kind == MediaKind::Tv && dl.season > 0 {
                                                if let Some(ep_sum) = dl.episodes_range_summary() {
                                                    span { class: "tag", "{ep_sum}" }
                                                } else {
                                                    span { class: "tag", {format!("S{:02}", dl.season)} }
                                                }
                                            }
                                            if let Some(q) = dl.quality_short() {
                                                span { class: "tag", "{q}" }
                                            }
                                            if let Some(v) = dl.voice.as_deref().filter(|v| !v.is_empty()) {
                                                span { class: "tag", "{v}" }
                                            }
                                            span { class: "tag acc", "{dl.status_text()}" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    div { class: "user-meta-row",
                        StatusDropdown { status, selectable: selectable_statuses.to_vec(), on_status }
                        Stars {
                            rating: my_rating,
                            effective: effective_rating,
                            show_caption: true,
                            on_rate,
                        }
                    }
                    }
                    if !peers.is_empty() {
                        div { class: "peers-strip",
                            span { class: "peers-lbl",
                                Icon { svg: icons::USERS, class: "ic xs" }
                                "Участники:"
                            }
                            for p in peers.iter() {
                                span {
                                    key: "{p.user_id}",
                                    class: if p.watching_now { "peer-chip live" } else { "peer-chip" },
                                    span { class: "peer-av",
                                        AvatarContent {
                                            initial: initials(&p.name),
                                            url: p.avatar_url.clone(),
                                            alt: p.name.clone(),
                                        }
                                    }
                                    span { class: "peer-name", "{p.name}" }
                                    if p.watching_now {
                                        span { class: "peer-meta live", "смотрит" }
                                    } else if let Some(st) = p.status {
                                        span { class: "peer-meta", "{st.label()}" }
                                    }
                                    if let Some(r) = p.rating {
                                        span { class: "peer-rate", "★ {format_rating_short(r)}" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(season) = season.filter(|_| !season_failed) {
            {
                let all: Vec<i32> = season.episodes.iter().map(|e| e.number).collect();
                let total_in_s = all.len();
                let done_in_s = all
                    .iter()
                    .filter(|n| progress.iter().any(|p| p.season == season.number && p.episode == **n && p.finished))
                    .count();
                let all_done = total_in_s > 0 && done_in_s == total_in_s;
                let s_num = season.number;
                let srv_in_s = if s_num > 0 {
                    all.iter()
                        .filter(|&&n| {
                            title_downloads
                                .iter()
                                .any(|p| p.is_ready_for(MediaKind::Tv, s_num, n))
                        })
                        .count()
                } else {
                    0
                };
                let sr = season_ratings.iter().find(|r| r.season == s_num);
                let sr_manual = sr.and_then(|r| r.manual_rating);
                let sr_eff = sr.and_then(|r| r.effective_rating);
                rsx! {
                    section { id: "series-seasons-anchor", class: "section",
                        div { class: "sec-head",
                            h2 { "Сезоны и серии" }
                            if total_in_s > 0 {
                                div { class: "season-head-r",
                                    if s_num > 0 {
                                        if let Some(on_rs) = on_rate_season {
                                            Stars {
                                                rating: sr_manual,
                                                effective: sr_eff,
                                                compact: true,
                                                on_rate: move |r| on_rs.call((s_num, r)),
                                            }
                                        }
                                    }
                                    span { class: "sec-sub", "{done_in_s} из {total_in_s} просмотрено" }
                                    if srv_in_s > 0 {
                                        span {
                                            class: "sec-sub srv",
                                            onmounted: move |e| tip.mount(3, e.data()),
                                            onmouseenter: move |_| tip.show(3, "Скачано серий на сервер в этом сезоне"),
                                            onmouseleave: move |_| tip.hide(3),
                                            Icon { svg: icons::DOWNLOAD, class: "ic xs" }
                                            "{srv_in_s} скачано"
                                        }
                                    }
                                    if s_num > 0 {
                                        {
                                            let s_rel_lbl = season_release_label
                                                .clone()
                                                .unwrap_or_else(|| format!("Раздача {s_num} сезона"));
                                            let s_rel_active = season_release_label.is_some();
                                            let on_sr = on_change_season_release;
                                            let on_cr = on_change_release;
                                            rsx! {
                                                button {
                                                    class: if s_rel_active { "chip sm active" } else { "chip sm" },
                                                    onmounted: move |e| tip.mount(4, e.data()),
                                                    onmouseenter: move |_| tip.show(4, "Выбрать раздачу для этого сезона"),
                                                    onmouseleave: move |_| tip.hide(4),
                                                    onmousedown: move |_| tip.hide(4),
                                                    onclick: move |_| {
                                                        if let Some(cb) = on_sr {
                                                            cb.call(s_num);
                                                        } else {
                                                            on_cr.call(PlayTarget { season: s_num, episode: 0, position_sec: 0.0 });
                                                        }
                                                    },
                                                    Icon { svg: icons::SWAP, class: "ic xs" }
                                                    "{s_rel_lbl}"
                                                }
                                            }
                                        }
                                    }
                                    button {
                                        class: if all_done { "chip sm active" } else { "chip sm" },
                                        onclick: move |_| on_mark.call((s_num, all.clone(), !all_done)),
                                        Icon { svg: icons::CHECK, class: "ic xs" }
                                        if all_done { "Снять отметки" } else { "Отметить сезон" }
                                    }
                                }
                            }
                        }
                        SeasonTabs { details: details.seasons.clone(), active: Some(season.number), on_season }
                        for issue in edit_notices.iter().filter(|issue| issue.episode.is_none()).cloned() {
                            EpisodeEditFeedback { issue }
                        }
                        if season.episodes.is_empty() {
                            p { class: "muted", "У этого сезона пока нет серий." }
                        }
                        div { class: "ep-list",
                            for ep in season.episodes.iter().cloned() {
                                {
                                    let ep_num = ep.number;
                                    let ep_r = episode_ratings
                                        .iter()
                                        .find(|r| r.season == season.number && r.episode == ep_num)
                                        .map(|r| r.rating);
                                    let ep_dl = episode_download_info(&title_downloads, season.number, ep_num);
                                    let ep_dl_starting = downloading_episode == Some((season.number, ep_num));
                                    rsx! {
                                        EpisodeRow {
                                            key: "{ep.number}",
                                            tmdb_id: s.tmdb_id,
                                            season: season.number,
                                            number: ep.number,
                                            name: ep.name.clone(),
                                            overview: ep.overview.clone(),
                                            still_path: ep.still_path.clone(),
                                            runtime_min: ep.runtime_min,
                                            air_date: ep.air_date.clone(),
                                            progress: progress.iter().find(|p| p.season == season.number && p.episode == ep.number).cloned(),
                                            current: current == Some((season.number, ep.number)),
                                            rating: ep_r,
                                            viewing: viewings.iter().find(|v| v.season == season.number && v.episode == ep.number).cloned(),
                                            download: ep_dl,
                                            download_starting: ep_dl_starting,
                                            on_play,
                                            on_change_release: on_change_episode_release.unwrap_or(on_change_release),
                                            on_mark,
                                            on_rate: move |r| {
                                                if let Some(cb) = on_rate_episode {
                                                    cb.call((s_num, ep_num, r));
                                                }
                                            },
                                            on_download: on_download_episode,
                                            on_cancel_download: on_cancel_episode_download,
                                        }
                                        for issue in edit_notices.iter().filter(|issue| issue.episode == Some(ep_num)).cloned() {
                                            EpisodeEditFeedback { issue }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        } else if !details.seasons.is_empty() {
            section { id: "series-seasons-anchor", class: "section",
                h2 { "Сезоны и серии" }
                SeasonTabs { details: details.seasons.clone(), active: selected_season, on_season }
                if season_failed {
                    p { role: "status", "Не удалось загрузить серии выбранного сезона." }
                    if let Some(retry) = on_retry_season {
                        button { class: "btn glass sm", onclick: move |_| retry.call(()), "Повторить загрузку серий" }
                    }
                } else {
                    p { class: "muted", role: "status", "Загружаем серии…" }
                }
            }
        }
    }
}

#[component]
fn EpisodeEditFeedback(issue: EpisodeEditNotice) -> Element {
    rsx! {
        div { class: "panel muted-box",
            p { role: "status", "{issue.message}" }
            button { class: "btn glass sm", onclick: move |_| issue.retry.call(()), "Повторить" }
        }
    }
}

#[component]
fn SeasonTabs(details: Vec<kino_core::SeasonSummary>, active: Option<i32>, on_season: EventHandler<i32>) -> Element {
    let use_nums = details.len() > 1 && details.iter().all(|s| s.number >= 0);
    rsx! {
        div { class: "chips season-chips",
            for ss in details {
                button {
                    class: if Some(ss.number) == active { "chip active" } else { "chip" },
                    "aria-pressed": "{Some(ss.number) == active}",
                    "aria-label": "{ss.name}",
                    onclick: move |_| on_season.call(ss.number),
                    if use_nums && ss.number > 0 {
                        span { class: "season-lbl-desk", "{ss.name}" }
                        span { class: "season-lbl-mob", "{ss.number}" }
                    } else {
                        "{ss.name}"
                    }
                }
            }
        }
    }
}

/// What goes below the description: the cast, then what to watch next.
/// Loaded apart from the title, so a slow or failing TMDB never blanks the page.
#[component]
pub fn TitleExtrasView(
    extras: TitleExtras,
    on_open: EventHandler<TitleSummary>,
    /// An actor was tapped: their id.
    on_person: EventHandler<i64>,
) -> Element {
    let cast_len = extras.cast.len();
    rsx! {
        if !extras.cast.is_empty() {
            section { class: "section cast-section",
                h2 { "В ролях" }
                ScrollRow { row_class: "row cast".to_owned(), items_len: cast_len,
                    for c in extras.cast {
                        CastCard { key: "{c.id}", person: c, on_person }
                    }
                }
            }
        }
        if !extras.collection.is_empty() {
            PosterRow {
                title: "Франшиза",
                subtitle: extras.collection_name,
                items: extras.collection,
                on_open,
            }
        }
        if !extras.recommendations.is_empty() {
            PosterRow { title: "Рекомендации", items: extras.recommendations, on_open }
        }
        if !extras.similar.is_empty() {
            PosterRow { title: "Похожие", items: extras.similar, on_open }
        }
    }
}

#[component]
fn CastCard(person: CastMember, on_person: EventHandler<i64>) -> Element {
    let id = person.id;
    let href = person_href(id);
    rsx! {
        a {
            class: "cast-card",
            href: "{href}",
            onclick: move |e: Event<MouseData>| {
                if is_plain_primary_click(&e) {
                    e.prevent_default();
                    on_person.call(id);
                }
            },
            onauxclick: handle_aux_click,
            div { class: "avatar",
                if let Some(p) = &person.profile_path {
                    img { src: image_url(p, ImageSize::Profile), alt: "{person.name}", loading: "lazy" }
                } else {
                    div { class: "placeholder", style: "background: {fallback_bg(person.id)}", "{initials(&person.name)}" }
                }
            }
            div { class: "who", "{person.name}" }
            if let Some(role) = &person.character { div { class: "role", "{role}" } }
        }
    }
}

/// An actor: photo, a few facts, the biography and everything they played in.
#[component]
pub fn PersonView(person: PersonDetails, on_open: EventHandler<TitleSummary>) -> Element {
    let mut expanded = use_signal(|| false);
    let mut facts: Vec<(&str, String)> = Vec::new();
    if let Some(b) = &person.birthday {
        facts.push(("Родился", ru_date(b)));
    }
    if let Some(d) = &person.deathday {
        facts.push(("Умер", ru_date(d)));
    }
    if let Some(p) = &person.place_of_birth {
        facts.push(("Место рождения", p.clone()));
    }
    // A short biography needs no "read more".
    let long = person.biography.as_ref().is_some_and(|b| b.chars().count() > 420);
    let n = person.credits.len();
    rsx! {
        section { class: "section person",
            div { class: "person-head",
                div { class: "person-photo",
                    if let Some(p) = &person.profile_path {
                        img { src: image_url(p, ImageSize::Poster), alt: "{person.name}" }
                    } else {
                        div { class: "placeholder", style: "background: {fallback_bg(person.id)}", "{initials(&person.name)}" }
                    }
                }
                div { class: "person-info",
                    h1 { "{person.name}" }
                    if !facts.is_empty() {
                        dl { class: "facts",
                            for (k, v) in facts {
                                dt { "{k}" } dd { "{v}" }
                            }
                        }
                    }
                    if let Some(bio) = &person.biography {
                        p { class: if expanded() || !long { "bio" } else { "bio clamp" }, "{bio}" }
                        if long {
                            button { class: "link", onclick: move |_| expanded.toggle(),
                                if expanded() { "Свернуть" } else { "Читать полностью" }
                            }
                        }
                    }
                }
            }
        }
        section { class: "section",
            h2 { "Фильмография" }
            if n == 0 {
                p { class: "muted", "TMDB не знает, где снимался этот актёр." }
            } else {
                div { class: "grid",
                    for item in person.credits {
                        PosterCard { key: "{item.kind.as_str()}{item.tmdb_id}", item, on_open }
                    }
                }
            }
        }
    }
}

/// "Брайан Крэнстон" → "БК".
fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .flat_map(char::to_uppercase)
        .collect()
}

#[derive(Clone, PartialEq)]
struct EpisodeDownloadInfo {
    preload_id: i64,
    state: PreloadState,
    compact_text: String,
    status_text: String,
    quality: Option<String>,
    voice: Option<String>,
    size_bytes: Option<i64>,
    requested_by: Option<String>,
    can_delete: bool,
}

fn episode_download_info(downloads: &[PreloadItem], season: i32, episode: i32) -> Option<EpisodeDownloadInfo> {
    let mut best: Option<(u8, bool, chrono::DateTime<chrono::Utc>, EpisodeDownloadInfo)> = None;
    for p in downloads {
        if p.state == PreloadState::Deleted || p.kind != MediaKind::Tv {
            continue;
        }
        if p.season != 0 && p.season != season && p.episode_for(season, episode).is_none() {
            continue;
        }
        let ep_opt = p.episode_for(season, episode);
        let candidate = if p.is_ready_for(MediaKind::Tv, season, episode) {
            let sz = ep_opt
                .and_then(|e| e.size_bytes)
                .or_else(|| p.whole_torrent.then_some(p.size_bytes).flatten());
            Some((
                3u8,
                EpisodeDownloadInfo {
                    preload_id: p.id,
                    state: PreloadState::Ready,
                    compact_text: "Скачан".to_owned(),
                    status_text: "Скачан".to_owned(),
                    quality: p.quality_short().map(str::to_owned),
                    voice: p.voice.clone(),
                    size_bytes: sz,
                    requested_by: p.requested_by.clone(),
                    can_delete: p.can_delete,
                },
            ))
        } else if !p.whole_torrent {
            ep_opt.and_then(|ep| match ep.state {
                PreloadState::Queued | PreloadState::Downloading => Some((
                    2u8,
                    EpisodeDownloadInfo {
                        preload_id: p.id,
                        state: ep.state,
                        compact_text: ep.compact_status_text(p.dl_phase, p.speed_bps),
                        status_text: ep.status_text(p.dl_phase, p.speed_bps),
                        quality: p.quality_short().map(str::to_owned),
                        voice: p.voice.clone(),
                        size_bytes: ep.size_bytes,
                        requested_by: p.requested_by.clone(),
                        can_delete: p.can_delete,
                    },
                )),
                PreloadState::Failed => Some((
                    1u8,
                    EpisodeDownloadInfo {
                        preload_id: p.id,
                        state: PreloadState::Failed,
                        compact_text: "Ошибка".to_owned(),
                        status_text: "Ошибка".to_owned(),
                        quality: p.quality_short().map(str::to_owned),
                        voice: p.voice.clone(),
                        size_bytes: ep.size_bytes,
                        requested_by: p.requested_by.clone(),
                        can_delete: p.can_delete,
                    },
                )),
                PreloadState::Ready | PreloadState::Deleted => None,
            })
        } else {
            match p.state {
                PreloadState::Queued | PreloadState::Downloading => {
                    let (st, compact, status) = match ep_opt {
                        Some(ep) => (
                            ep.state,
                            ep.compact_status_text(p.dl_phase, p.speed_bps),
                            ep.status_text(p.dl_phase, p.speed_bps),
                        ),
                        None => (p.state, p.compact_status_text(), p.status_text()),
                    };
                    Some((
                        2u8,
                        EpisodeDownloadInfo {
                            preload_id: p.id,
                            state: st,
                            compact_text: compact,
                            status_text: status,
                            quality: p.quality_short().map(str::to_owned),
                            voice: p.voice.clone(),
                            size_bytes: ep_opt.and_then(|e| e.size_bytes),
                            requested_by: p.requested_by.clone(),
                            can_delete: p.can_delete,
                        },
                    ))
                }
                PreloadState::Failed => Some((
                    1u8,
                    EpisodeDownloadInfo {
                        preload_id: p.id,
                        state: PreloadState::Failed,
                        compact_text: "Ошибка".to_owned(),
                        status_text: "Ошибка".to_owned(),
                        quality: p.quality_short().map(str::to_owned),
                        voice: p.voice.clone(),
                        size_bytes: None,
                        requested_by: p.requested_by.clone(),
                        can_delete: p.can_delete,
                    },
                )),
                PreloadState::Ready | PreloadState::Deleted => None,
            }
        };
        if let Some((rank, info)) = candidate {
            let key = (rank, info.can_delete, p.requested_at);
            let replace = best.as_ref().is_none_or(|(r, d, t, _)| key > (*r, *d, *t));
            if replace {
                best = Some((rank, info.can_delete, p.requested_at, info));
            }
        }
    }
    best.map(|(_, _, _, info)| info)
}

#[component]
fn ViewingBadge(label: String, dates: Vec<chrono::DateTime<chrono::Utc>>) -> Element {
    let moscow = chrono::FixedOffset::east_opt(3 * 3600).expect("UTC+3");
    let mut open = use_signal(|| false);
    rsx! {
        div { class: if open() { "viewing-dates is-open" } else { "viewing-dates" },
            button {
                class: "proj-pill",
                "aria-expanded": open(),
                onclick: move |_| open.toggle(),
                onblur: move |_| open.set(false),
                "{label}"
            }
            div { class: "viewing-dates-list",
                for date in dates {
                    div { "{date.with_timezone(&moscow).format(\"%d.%m.%Y\")}" }
                }
            }
        }
    }
}

#[component]
fn EpisodeRow(
    tmdb_id: i64,
    season: i32,
    number: i32,
    name: String,
    overview: Option<String>,
    still_path: Option<String>,
    runtime_min: Option<i32>,
    air_date: Option<String>,
    progress: Option<Progress>,
    current: bool,
    #[props(default)] rating: Option<i16>,
    #[props(default)] viewing: Option<kino_core::Viewing>,
    #[props(default)] download: Option<EpisodeDownloadInfo>,
    #[props(default)] download_starting: bool,
    on_play: EventHandler<PlayTarget>,
    on_change_release: EventHandler<PlayTarget>,
    on_mark: EventHandler<(i32, Vec<i32>, bool)>,
    #[props(default)] on_rate: Option<EventHandler<Option<i16>>>,
    #[props(default)] on_download: Option<EventHandler<PlayTarget>>,
    #[props(default)] on_cancel_download: Option<EventHandler<(i64, i32, i32)>>,
) -> Element {
    let mut confirm_del = use_signal(|| false);
    let tip = use_tip();
    let mut sub = Vec::new();
    if let Some(m) = runtime_min {
        sub.push(format!("{m} мин"));
    }
    if let Some(d) = &air_date {
        sub.push(ru_date(d));
    }
    let sub = sub.join(" · ");
    let resume_at = progress
        .as_ref()
        .filter(|p| !p.finished)
        .map(|p| p.position_sec)
        .unwrap_or(0.0);
    let target = PlayTarget {
        season,
        episode: number,
        position_sec: resume_at,
    };
    let target_rel = target.clone();
    let target_dl = target.clone();
    let done = progress.as_ref().is_some_and(|p| p.finished);
    let has_viewings = viewing.as_ref().is_some_and(|v| !v.completed_at.is_empty());
    let in_prog_pct = progress
        .as_ref()
        .filter(|p| !p.finished && p.duration_sec > 0.0 && p.position_sec > 0.0)
        .map(percent);
    let ep_tag = format!("E{number:02}");
    let dl_tooltip = download.as_ref().map(|dl| {
        let mut parts = vec![dl.status_text.clone()];
        if let Some(q) = &dl.quality {
            parts.push(q.clone());
        }
        if let Some(v) = dl.voice.as_deref().filter(|v| !v.is_empty()) {
            parts.push(v.to_owned());
        }
        if let Some(sz) = dl.size_bytes.filter(|&b| b > 0) {
            parts.push(human_size(sz as u64));
        }
        if let Some(who) = &dl.requested_by {
            parts.push(format!("скачал: {who}"));
        }
        parts.join(" · ")
    });
    rsx! {
        div { class: if current { "ep-card current" } else { "ep-card" },
            button {
                class: "ep-still",
                onmounted: move |e| tip.mount(0, e.data()),
                onmouseenter: move |_| tip.show(0, format!("Смотреть серию {number}")),
                onmouseleave: move |_| tip.hide(0),
                onmousedown: move |_| tip.hide(0),
                onclick: move |_| on_play.call(target.clone()),
                if let Some(sp) = &still_path {
                    img { src: image_url(sp, ImageSize::Still), alt: "{name}", loading: "lazy" }
                } else {
                    div { class: "ep-still-ph", style: "background: {fallback_bg(tmdb_id + i64::from(season * 100 + number))}" }
                }
                span { class: "ep-num-tag", "{ep_tag}" }
                span { class: if current { "ep-play-dot show" } else { "ep-play-dot" },
                    Icon { svg: icons::PLAY, class: "ic sm" }
                }
                if let Some(pct) = in_prog_pct {
                    div { class: "ep-bar",
                        div { style: "width: {pct:.1}%" }
                    }
                }
            }
            button {
                class: "ep-body",
                onclick: move |_| on_play.call(PlayTarget { season, episode: number, position_sec: resume_at }),
                div { class: "ep-title", "{number}. {name}" }
                if !sub.is_empty() || download_starting || download.is_some() {
                    span { class: "ep-meta-row",
                        if !sub.is_empty() {
                            span { class: "ep-meta", "{sub}" }
                        }
                        if download_starting {
                            span { class: "ep-dl-pill busy",
                                Icon { svg: icons::DOWNLOAD, class: "ic xs" }
                                "Запуск…"
                            }
                        } else if let Some(dl) = &download {
                            {
                                let dl_tip = dl_tooltip.clone().unwrap_or_default();
                                match dl.state {
                                    PreloadState::Ready => {
                                        let sz_txt = dl.size_bytes.filter(|&b| b > 0).map(|b| human_size(b as u64));
                                        let lbl = match sz_txt {
                                            Some(sz) => format!("Скачан · {sz}"),
                                            None => "Скачан".to_owned(),
                                        };
                                        rsx! {
                                            span {
                                                class: "ep-dl-pill ready",
                                                onmounted: move |e| tip.mount(1, e.data()),
                                                onmouseenter: move |_| tip.show(1, dl_tip.clone()),
                                                onmouseleave: move |_| tip.hide(1),
                                                Icon { svg: icons::CHECK, class: "ic xs" }
                                                "{lbl}"
                                            }
                                        }
                                    }
                                    PreloadState::Queued | PreloadState::Downloading => rsx! {
                                        span {
                                            class: "ep-dl-pill busy",
                                            onmounted: move |e| tip.mount(1, e.data()),
                                            onmouseenter: move |_| tip.show(1, dl_tip.clone()),
                                            onmouseleave: move |_| tip.hide(1),
                                            Icon { svg: icons::DOWNLOAD, class: "ic xs" }
                                            "{dl.compact_text}"
                                        }
                                    },
                                    PreloadState::Failed => rsx! {
                                        span {
                                            class: "ep-dl-pill fail",
                                            onmounted: move |e| tip.mount(1, e.data()),
                                            onmouseenter: move |_| tip.show(1, dl_tip.clone()),
                                            onmouseleave: move |_| tip.hide(1),
                                            "Ошибка загрузки"
                                        }
                                    },
                                    PreloadState::Deleted => rsx! {},
                                }
                            }
                        }
                    }
                }
                if let Some(desc) = overview.as_deref().filter(|d| !d.is_empty()) {
                    div { class: "ep-desc", "{desc}" }
                }
            }
            div { class: "ep-right",
                if let Some(viewing) = viewing.filter(|v| !v.completed_at.is_empty()) {
                    {
                        let count = viewing.completed_at.len();
                        let label = if done {
                            if count > 1 {
                                format!("Просмотрено ×{count}")
                            } else {
                                "Просмотрено 1 раз".to_owned()
                            }
                        } else {
                            format!("{}-й просмотр", count + 1)
                        };
                        rsx! { ViewingBadge { label, dates: viewing.completed_at } }
                    }
                }
                match &progress {
                    Some(p) if p.finished && !has_viewings => rsx! { div { class: "ep-state done", "Просмотрено" } },
                    Some(p) if p.finished => rsx! {},
                    Some(p) if p.duration_sec > 0.0 => rsx! { div { class: "ep-state", "{clock(p.position_sec)} из {clock(p.duration_sec)}" } },
                    Some(p) if p.position_sec > 0.0 => rsx! { div { class: "ep-state", "на {clock(p.position_sec)}" } },
                    _ => rsx! {},
                }
                if season > 0 {
                    if let Some(cb) = on_rate {
                        Stars {
                            rating,
                            compact: true,
                            on_rate: move |r| cb.call(r),
                        }
                    }
                }
                div { class: "ep-acts",
                    if download_starting {
                        button {
                            class: "round-act busy",
                            "aria-label": "Запуск загрузки серии на сервер",
                            onmounted: move |e| tip.mount(2, e.data()),
                            onmouseenter: move |_| tip.show(2, "Запуск загрузки серии на сервер…"),
                            onmouseleave: move |_| tip.hide(2),
                            disabled: true,
                            Icon { svg: icons::DOWNLOAD, class: "ic sm" }
                        }
                    } else if let Some(dl) = download.clone() {
                        match dl.state {
                            PreloadState::Ready => {
                                let pid = dl.preload_id;
                                if dl.can_delete {
                                    if let Some(cb) = on_cancel_download {
                                        let confirm = confirm_del();
                                        let tip_txt = if confirm {
                                            "Нажмите ещё раз, чтобы удалить серию с сервера"
                                        } else {
                                            "Скачан на сервер (нажмите для удаления)"
                                        };
                                        rsx! {
                                            button {
                                                class: if confirm { "round-act danger-confirm" } else { "round-act srv" },
                                                "aria-label": "{tip_txt}",
                                                onmounted: move |e| tip.mount(2, e.data()),
                                                onmouseenter: move |_| tip.show(2, tip_txt),
                                                onmouseleave: move |_| tip.hide(2),
                                                onmousedown: move |_| tip.hide(2),
                                                onblur: move |_| confirm_del.set(false),
                                                onclick: move |_| {
                                                    if *confirm_del.peek() {
                                                        confirm_del.set(false);
                                                        cb.call((pid, season, number));
                                                    } else {
                                                        confirm_del.set(true);
                                                    }
                                                },
                                                Icon { svg: if confirm { icons::TRASH } else { icons::DOWNLOAD }, class: "ic sm" }
                                            }
                                        }
                                    } else {
                                        rsx! {
                                            span {
                                                class: "round-act srv ro",
                                                onmounted: move |e| tip.mount(2, e.data()),
                                                onmouseenter: move |_| tip.show(2, "Скачан на сервер"),
                                                onmouseleave: move |_| tip.hide(2),
                                                Icon { svg: icons::DOWNLOAD, class: "ic sm" }
                                            }
                                        }
                                    }
                                } else {
                                    let tip_txt = match &dl.requested_by {
                                        Some(who) => format!("Скачан на сервер ({who})"),
                                        None => "Скачан на сервер".to_owned(),
                                    };
                                    rsx! {
                                        span {
                                            class: "round-act srv ro",
                                            onmounted: move |e| tip.mount(2, e.data()),
                                            onmouseenter: move |_| tip.show(2, tip_txt.clone()),
                                            onmouseleave: move |_| tip.hide(2),
                                            Icon { svg: icons::DOWNLOAD, class: "ic sm" }
                                        }
                                    }
                                }
                            }
                            PreloadState::Queued | PreloadState::Downloading => {
                                let pid = dl.preload_id;
                                if dl.can_delete {
                                    if let Some(cb) = on_cancel_download {
                                        let confirm = confirm_del();
                                        let tip_txt = if confirm {
                                            "Нажмите ещё раз, чтобы отменить скачивание серии"
                                        } else {
                                            "Скачивается на сервер (нажмите для отмены)"
                                        };
                                        rsx! {
                                            button {
                                                class: if confirm { "round-act danger-confirm" } else { "round-act busy" },
                                                "aria-label": "{tip_txt}",
                                                onmounted: move |e| tip.mount(2, e.data()),
                                                onmouseenter: move |_| tip.show(2, tip_txt),
                                                onmouseleave: move |_| tip.hide(2),
                                                onmousedown: move |_| tip.hide(2),
                                                onblur: move |_| confirm_del.set(false),
                                                onclick: move |_| {
                                                    if *confirm_del.peek() {
                                                        confirm_del.set(false);
                                                        cb.call((pid, season, number));
                                                    } else {
                                                        confirm_del.set(true);
                                                    }
                                                },
                                                Icon { svg: if confirm { icons::CLOSE } else { icons::DOWNLOAD }, class: "ic sm" }
                                            }
                                        }
                                    } else {
                                        let st_txt = dl.status_text.clone();
                                        rsx! {
                                            span {
                                                class: "round-act busy ro",
                                                onmounted: move |e| tip.mount(2, e.data()),
                                                onmouseenter: move |_| tip.show(2, st_txt.clone()),
                                                onmouseleave: move |_| tip.hide(2),
                                                Icon { svg: icons::DOWNLOAD, class: "ic sm" }
                                            }
                                        }
                                    }
                                } else {
                                    let st_txt = dl.status_text.clone();
                                    rsx! {
                                        span {
                                            class: "round-act busy ro",
                                            onmounted: move |e| tip.mount(2, e.data()),
                                            onmouseenter: move |_| tip.show(2, st_txt.clone()),
                                            onmouseleave: move |_| tip.hide(2),
                                            Icon { svg: icons::DOWNLOAD, class: "ic sm" }
                                        }
                                    }
                                }
                            }
                            PreloadState::Failed | PreloadState::Deleted => {
                                if let (true, Some(cb)) = (season > 0, on_download) {
                                    rsx! {
                                        button {
                                            class: "round-act",
                                            "aria-label": "Скачать серию на сервер",
                                            onmounted: move |e| tip.mount(2, e.data()),
                                            onmouseenter: move |_| tip.show(2, "Повторить скачивание серии на сервер"),
                                            onmouseleave: move |_| tip.hide(2),
                                            onmousedown: move |_| tip.hide(2),
                                            onclick: move |_| cb.call(target_dl.clone()),
                                            Icon { svg: icons::DOWNLOAD, class: "ic sm" }
                                        }
                                    }
                                } else {
                                    rsx! {}
                                }
                            }
                        }
                    } else if let (true, Some(cb)) = (season > 0, on_download) {
                        button {
                            class: "round-act",
                            "aria-label": "Скачать серию на сервер",
                            onmounted: move |e| tip.mount(2, e.data()),
                            onmouseenter: move |_| tip.show(2, "Скачать серию на сервер"),
                            onmouseleave: move |_| tip.hide(2),
                            onmousedown: move |_| tip.hide(2),
                            onclick: move |_| cb.call(target_dl.clone()),
                            Icon { svg: icons::DOWNLOAD, class: "ic sm" }
                        }
                    }
                    button {
                        class: "round-act",
                        "aria-label": "Выбрать раздачу для этой серии",
                        onmounted: move |e| tip.mount(3, e.data()),
                        onmouseenter: move |_| tip.show(3, "Выбрать раздачу для этой серии"),
                        onmouseleave: move |_| tip.hide(3),
                        onmousedown: move |_| tip.hide(3),
                        onclick: move |_| on_change_release.call(target_rel.clone()),
                        Icon { svg: icons::SWAP, class: "ic sm" }
                    }
                    button {
                        class: if done { "round-act done" } else { "round-act" },
                        "aria-label": if done { "Снять отметку" } else { "Отметить просмотренной" },
                        onmounted: move |e| tip.mount(4, e.data()),
                        onmouseenter: move |_| tip.show(4, if done { "Снять отметку" } else { "Отметить просмотренной" }),
                        onmouseleave: move |_| tip.hide(4),
                        onmousedown: move |_| tip.hide(4),
                        onclick: move |_| on_mark.call((season, vec![number], !done)),
                        Icon { svg: icons::CHECK, class: "ic sm" }
                    }
                }
            }
        }
    }
}

fn status_dot_class(st: Option<TitleStatus>) -> &'static str {
    match st {
        Some(TitleStatus::Watching) => "st-dot watching",
        Some(TitleStatus::WaitingEpisode | TitleStatus::WaitingRelease) => "st-dot waiting",
        Some(TitleStatus::Want) => "st-dot want",
        Some(TitleStatus::Watched) => "st-dot watched",
        Some(TitleStatus::Dropped) => "st-dot dropped",
        None => "st-dot none",
    }
}

/// Compact mutually-exclusive status dropdown grouped into manual and automatic choices.
#[component]
pub fn StatusDropdown(
    status: Option<TitleStatus>,
    #[props(default)] selectable: Vec<TitleStatus>,
    on_status: EventHandler<Option<TitleStatus>>,
) -> Element {
    let mut open = use_signal(|| false);
    let label = status.map_or("Статус просмотра", TitleStatus::label);
    let options: &[TitleStatus] = if selectable.is_empty() {
        &TitleStatus::ALL
    } else {
        &selectable
    };
    let (manual, automatic): (Vec<TitleStatus>, Vec<TitleStatus>) =
        options.iter().copied().partition(|st| st.is_manual());
    rsx! {
        div { class: "status-dd-wrap",
            if open() {
                div { class: "dd-backdrop", onclick: move |_| open.set(false) }
            }
            button {
                class: if open() { "status-dd-btn open" } else { "status-dd-btn" },
                "aria-expanded": "{open()}",
                onclick: move |_| open.toggle(),
                span { class: "status-dd-left",
                    span { class: "{status_dot_class(status)}" }
                    span { "{label}" }
                }
                Icon { svg: icons::CHEV_D, class: "ic sm muted" }
            }
            if open() {
                div { class: "status-menu",
                    for st in manual.iter().copied() {
                        button {
                            class: if status == Some(st) { "st-item on" } else { "st-item" },
                            onclick: move |_| {
                                open.set(false);
                                on_status.call(Some(st));
                            },
                            span { class: "st-item-l",
                                span { class: "{status_dot_class(Some(st))}" }
                                span { "{st.label()}" }
                            }
                        }
                    }
                    if !manual.is_empty() && !automatic.is_empty() {
                        div { class: "st-div" }
                    }
                    for st in automatic.iter().copied() {
                        button {
                            class: if status == Some(st) { "st-item on" } else { "st-item" },
                            onclick: move |_| {
                                open.set(false);
                                on_status.call(Some(st));
                            },
                            span { class: "st-item-l",
                                span { class: "{status_dot_class(Some(st))}" }
                                span { "{st.label()}" }
                            }
                        }
                    }
                    if status.is_some() {
                        div { class: "st-div" }
                        button {
                            class: "st-item clear",
                            onclick: move |_| {
                                open.set(false);
                                on_status.call(None);
                            },
                            span { class: "st-item-l",
                                Icon { svg: icons::CLOSE, class: "ic xs" }
                                span { "Сбросить статус" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Interactive 1–5 star rating capsule with proportional fill, hover descriptions, and fractional display.
#[component]
pub fn Stars(
    rating: Option<i16>,
    #[props(default)] effective: Option<f32>,
    #[props(default)] compact: bool,
    #[props(default)] show_caption: bool,
    on_rate: EventHandler<Option<i16>>,
) -> Element {
    let mut hover = use_signal(|| None::<i16>);
    let mut popped = use_signal(|| None::<(i16, u32)>);
    let mut tick = use_signal(|| 0u32);
    let tip = use_tip();
    let hovered = hover();
    let display_val = hovered
        .map(f32::from)
        .or(effective)
        .or_else(|| rating.map(f32::from))
        .unwrap_or(0.0);
    let show_fraction =
        hovered.is_none() && effective.is_some_and(|e| (e - e.round()).abs() > 0.04 || rating.is_none());
    let pop_state = popped();
    rsx! {
        div {
            class: if compact { "rating-widget compact" } else { "rating-widget" },
            role: "radiogroup",
            "aria-label": "Ваша оценка",
            onmouseleave: move |_| {
                hover.set(None);
                tip.hide_all();
            },
            if show_caption {
                if let Some(h) = hovered {
                    div { class: "rating-tip", "{h}★ — {rating_description(h)}" }
                }
            }
            div { class: "rating-stars",
                for n in 1..=5i16 {
                    {
                        let fill = ((display_val - f32::from(n - 1)).clamp(0.0, 1.0) * 100.0).round();
                        let is_on = fill > 0.0;
                        let is_popped = !compact && pop_state.is_some_and(|(pn, _)| pn == n) && rating == Some(n);
                        let pop_key = if is_popped {
                            format!("star-{n}-{}", pop_state.map(|(_, t)| t).unwrap_or(0))
                        } else {
                            format!("star-{n}")
                        };
                        let cls = match (is_on, is_popped) {
                            (true, true) => "r-star on pop",
                            (true, false) => "r-star on",
                            _ => "r-star",
                        };
                        let desc = rating_description(n);
                        let tip_txt = if rating == Some(n) {
                            format!("{n}/5 — {desc} (нажмите, чтобы снять)")
                        } else {
                            format!("{n}/5 — {desc}")
                        };
                        let slot = n as u32;
                        rsx! {
                            button {
                                key: "{pop_key}",
                                class: "{cls}",
                                role: "radio",
                                "aria-checked": if rating == Some(n) { "true" } else { "false" },
                                "aria-label": "{n} из 5: {desc}",
                                onmounted: move |e| tip.mount(slot, e.data()),
                                onmouseenter: move |_| {
                                    hover.set(Some(n));
                                    if !show_caption {
                                        tip.show(slot, tip_txt.clone());
                                    }
                                },
                                onmouseleave: move |_| tip.hide(slot),
                                onmousedown: move |_| tip.hide(slot),
                                onclick: move |_| {
                                    let next = if rating == Some(n) { None } else { Some(n) };
                                    if let Some(v) = next {
                                        let t = tick() + 1;
                                        tick.set(t);
                                        popped.set(Some((v, t)));
                                    } else {
                                        popped.set(None);
                                    }
                                    on_rate.call(next);
                                },
                                span { class: "r-star-stack",
                                    span { class: "r-star-bg",
                                        Icon { svg: icons::STAR, class: "ic star-ic" }
                                    }
                                    span { class: "r-star-fill", style: "width: {fill:.0}%",
                                        Icon { svg: icons::STAR, class: "ic star-ic" }
                                    }
                                }
                                if is_popped {
                                    span { class: "r-spark",
                                        Icon { svg: icons::SPARKLE, class: "ic xs" }
                                    }
                                }
                            }
                        }
                    }
                }
                if show_fraction {
                    if let Some(eff) = effective {
                        span { class: "r-val", "{format_rating_short(eff)}" }
                    }
                }
            }
        }
    }
}

#[component]
pub fn LoginView(
    invite: Option<String>,
    error: Option<String>,
    #[props(default)] window_chrome: Option<WindowChrome>,
    children: Element,
) -> Element {
    rsx! {
        if let Some(chrome) = window_chrome {
            DesktopDragStrip { chrome }
        }
        div { class: "login-page",
            div { class: "login-glow" }
            div { class: "login-card",
                div { class: "login-brand", BrandMark {} }
                h1 { class: "login-title",
                    "Орловский "
                    em { "кинопоказ" }
                }
                p { class: "login-desc",
                    "Фильмы и сериалы с вашего домашнего сервера. Прогресс и выбранная раздача синхронизируются между телефоном, компьютером и ТВ."
                }
                if invite.is_some() {
                    p { class: "login-invite", "Вас пригласили. Войдите через Telegram, чтобы принять приглашение." }
                }
                {children}
                if let Some(e) = error {
                    p { class: "error login-err", "{e}" }
                }
            }
        }
    }
}

pub(crate) fn plural(n: usize, one: &'static str, few: &'static str, many: &'static str) -> &'static str {
    let (m10, m100) = (n % 10, n % 100);
    if m10 == 1 && m100 != 11 {
        one
    } else if (2..=4).contains(&m10) && !(12..=14).contains(&m100) {
        few
    } else {
        many
    }
}

/// `2013-08-11` → "11 авг 2013".
fn ru_date(d: &str) -> String {
    const MONTHS: [&str; 12] = [
        "янв", "фев", "мар", "апр", "мая", "июн", "июл", "авг", "сен", "окт", "ноя", "дек",
    ];
    let mut it = d.split('-');
    match (it.next(), it.next().and_then(|m| m.parse::<usize>().ok()), it.next()) {
        (Some(y), Some(m @ 1..=12), Some(day)) => format!("{} {} {y}", day.trim_start_matches('0'), MONTHS[m - 1]),
        _ => d.to_owned(),
    }
}

/// `2026-12-17` → `Some("17 дек")`.
fn short_ru_date(d: &str) -> Option<String> {
    const MONTHS: [&str; 12] = [
        "янв", "фев", "мар", "апр", "мая", "июн", "июл", "авг", "сен", "окт", "ноя", "дек",
    ];
    let mut it = d.split('-');
    let _y = it.next()?;
    let m = it.next()?.parse::<usize>().ok()?;
    let day = it.next()?;
    if (1..=12).contains(&m) {
        Some(format!("{} {}", day.trim_start_matches('0'), MONTHS[m - 1]))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initials_of_names() {
        assert_eq!(initials("Брайан Крэнстон"), "БК");
        assert_eq!(initials("cher"), "C");
        assert_eq!(initials(""), "");
    }

    #[test]
    fn plurals_and_dates() {
        assert_eq!(plural(1, "сезон", "сезона", "сезонов"), "сезон");
        assert_eq!(plural(3, "сезон", "сезона", "сезонов"), "сезона");
        assert_eq!(plural(11, "сезон", "сезона", "сезонов"), "сезонов");
        assert_eq!(ru_date("2013-08-01"), "1 авг 2013");
        assert_eq!(ru_date("soon"), "soon");
    }

    #[test]
    fn play_target_handles_next_season_and_finished_series() {
        use chrono::Utc;
        use kino_core::SeasonSummary;

        let season_sum = |number, episode_count| SeasonSummary {
            number,
            name: format!("S{number}"),
            episode_count,
            year: None,
        };
        let details = TitleDetails {
            summary: TitleSummary {
                kind: MediaKind::Tv,
                tmdb_id: 1,
                title: "Сериал".into(),
                original_title: None,
                year: Some(2020),
                poster_path: None,
                backdrop_path: None,
                rating: None,
                overview: None,
                user_rating: None,
                user_status: None,
                peers: vec![],
                preloaded: false,
            },
            genres: vec![],
            runtime_min: None,
            tagline: None,
            seasons: vec![season_sum(1, 2), season_sum(2, 3)],
            imdb_id: None,
            last_episode: Some((2, 3)),
            series_status: None,
            release_date: None,
            next_episode: None,
            alternative_titles: vec![],
            trailer_key: None,
        };
        let ep = |season, episode, finished| Progress {
            kind: MediaKind::Tv,
            tmdb_id: 1,
            season,
            episode,
            position_sec: 100.0,
            duration_sec: 200.0,
            finished,
            release: None,
            updated_at: Utc::now(),
        };

        let (_, lbl) = play_target(&details, &[ep(1, 2, true)]);
        assert_eq!(lbl, "Смотреть S02E01");

        let (t, lbl) = play_target(&details, &[ep(1, 1, true), ep(2, 3, true)]);
        assert_eq!((t.season, t.episode), (1, 1));
        assert_eq!(lbl, "Смотреть S01E01");
    }

    #[test]
    fn episode_download_info_distinguishes_ready_and_missing_episodes() {
        let now = chrono::Utc::now();
        let partial = PreloadItem {
            id: 9,
            kind: MediaKind::Tv,
            tmdb_id: 250703,
            season: 1,
            infohash: "b".repeat(40),
            title: Some("Аутсорс S01".into()),
            state: PreloadState::Downloading,
            progress: 0.7,
            size_bytes: Some(12_000_000_000),
            requested_at: now,
            ready_at: None,
            delete_after: None,
            watched: false,
            poster_path: None,
            media_title: Some("Аутсорс".into()),
            quality: Some("1080p".into()),
            voice: Some("Оригинал".into()),
            speed_bps: 10_000_000,
            dl_phase: kino_core::PreloadPhase::Downloading,
            whole_torrent: false,
            episodes: vec![
                kino_core::PreloadEpisodeItem {
                    season: 1,
                    episode: 1,
                    state: PreloadState::Ready,
                    progress: 1.0,
                    size_bytes: Some(2_000_000_000),
                    episode_name: None,
                    ready_at: Some(now),
                    delete_after: None,
                    watched: false,
                },
                kino_core::PreloadEpisodeItem {
                    season: 1,
                    episode: 8,
                    state: PreloadState::Downloading,
                    progress: 0.35,
                    size_bytes: Some(2_000_000_000),
                    episode_name: None,
                    ready_at: None,
                    delete_after: None,
                    watched: false,
                },
            ],
            requested_by: Some("A".into()),
            can_delete: false,
        };
        let ep1 = episode_download_info(std::slice::from_ref(&partial), 1, 1).expect("ep1 should match");
        assert_eq!(ep1.state, PreloadState::Ready);
        assert_eq!(ep1.requested_by.as_deref(), Some("A"));
        assert!(!ep1.can_delete);

        let ep8 = episode_download_info(std::slice::from_ref(&partial), 1, 8).expect("ep8 should match");
        assert_eq!(ep8.state, PreloadState::Downloading);

        assert!(episode_download_info(&[partial], 1, 7).is_none());
    }

    #[test]
    fn peer_card_chip_picks_accurate_label_and_tooltip() {
        let peer = |name: &str, status: Option<TitleStatus>, rating: Option<f32>, watching_now| PeerBadge {
            user_id: 1,
            name: name.to_owned(),
            avatar_url: None,
            status,
            rating,
            watching_now,
        };

        // Want-only peers do not clutter poster cards.
        assert_eq!(
            peer_card_chip(&[peer("Анна", Some(TitleStatus::Want), None, false)]),
            None
        );

        // High rating -> "Советуют" with details in tooltip.
        let (lbl, tip) = peer_card_chip(&[
            peer("Артём", Some(TitleStatus::Watched), Some(4.5), false),
            peer("Лена", Some(TitleStatus::Watching), None, true),
        ])
        .expect("should produce peer chip");
        assert_eq!(lbl, "Советуют");
        assert!(tip.contains("Артём · просмотрено · ★ 4.5"));
        assert!(tip.contains("Лена · смотрит сейчас"));

        // Watched without high rating -> "У друзей".
        let (lbl, _) = peer_card_chip(&[peer("Олег", Some(TitleStatus::Watched), Some(3.0), false)])
            .expect("watched peer should produce chip");
        assert_eq!(lbl, "У друзей");

        // Actively watching -> "Смотрят".
        let (lbl, _) = peer_card_chip(&[peer("Лена", Some(TitleStatus::Watching), None, true)])
            .expect("live peer should produce chip");
        assert_eq!(lbl, "Смотрят");
    }
}
