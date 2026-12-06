//! Release picker: the list of torrent releases for a title, with filters,
//! sorting and the remembered choice.

use dioxus::prelude::*;
pub use kino_core::{demo_releases as mock_releases, ReleaseOption};
use kino_core::{format_bitrate, MediaKind, PreloadItem, PreloadState, ReleaseChoiceUpdate, UserPrefs};

use crate::icons::{self, seeder_signal, Icon};
use crate::tooltip::{clear_active_tooltip, use_tip};

/// Video codecs a release can name.
pub const CODECS: [&str; 3] = ["H.264", "HEVC", "AV1"];
/// Choices for "at least N seeders", "at most N GB", and "at most N Mbit/s".
pub const SEEDER_STEPS: [u32; 4] = [5, 20, 50, 100];
pub const SIZE_STEPS: [u32; 5] = [5, 10, 20, 40, 80];
pub const BITRATE_STEPS: [u32; 5] = [10, 20, 30, 50, 80];

/// Seeds below this count make streaming unreliable; highlight preloading instead.
pub const LOW_SEEDS: u32 = 5;

/// Formats a byte count in binary GiB/MiB matching RuTracker, e.g. `"28.4 ГБ"`.
pub fn human_size(bytes: u64) -> String {
    kino_core::format_size(bytes)
}

fn quality_rank(q: &str) -> u32 {
    q.trim_end_matches('p').parse().unwrap_or(0)
}

fn quality_short(q: &str) -> &str {
    if q == "2160p" {
        "4K"
    } else {
        q
    }
}

/// Active filters; `None` means "any".
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReleaseFilter {
    pub quality: Option<String>,
    pub hdr: Option<bool>,
    pub dolby_vision: Option<bool>,
    pub subtitles: Option<bool>,
    pub voice: Option<String>,
    pub language: Option<String>,
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub tracker: Option<String>,
    pub year: Option<i32>,
    /// "H.264", "HEVC" or "AV1"; releases that do not say are left out.
    pub codec: Option<String>,
    /// Plays in the browser without re-encoding.
    pub direct_play: Option<bool>,
    /// At least this many seeders.
    pub min_seeders: Option<u32>,
    /// At most this many gigabytes.
    pub max_size_gb: Option<u32>,
    /// At most this many megabits per second (when bitrate is known or estimated).
    pub max_bitrate_mbps: Option<u32>,
    /// `Some(false)` hides multi-film collections (`"Без сборников"`).
    pub collection: Option<bool>,
    /// `Some(false)` hides theater copies (`"Без экранки (TS)"`).
    pub theater_copy: Option<bool>,
}

impl ReleaseFilter {
    /// Pre-filter a new season to the same quality and voice-over as last time.
    pub fn like(choice: &ReleaseChoiceUpdate) -> Self {
        Self {
            quality: choice.quality.clone(),
            voice: choice.voice.clone(),
            ..Self::default()
        }
    }

    /// The filters the user keeps in the profile.
    pub fn from_prefs(p: &UserPrefs) -> Self {
        Self {
            quality: p.quality.clone(),
            hdr: p.hdr,
            dolby_vision: p.dolby_vision,
            subtitles: p.subtitles,
            language: p.language.clone(),
            codec: p.codec.clone(),
            direct_play: p.direct_play,
            min_seeders: p.min_seeders.filter(|n| *n > 0),
            max_size_gb: p.max_size_gb.filter(|n| *n > 0),
            max_bitrate_mbps: p.max_bitrate_mbps.filter(|n| *n > 0),
            theater_copy: p.theater_copy,
            ..Self::default()
        }
    }

    /// This filter, with what is unset taken from `other`.
    pub fn or(self, other: Self) -> Self {
        Self {
            quality: self.quality.or(other.quality),
            hdr: self.hdr.or(other.hdr),
            dolby_vision: self.dolby_vision.or(other.dolby_vision),
            subtitles: self.subtitles.or(other.subtitles),
            voice: self.voice.or(other.voice),
            language: self.language.or(other.language),
            season: self.season.or(other.season),
            episode: self.episode.or(other.episode),
            tracker: self.tracker.or(other.tracker),
            year: self.year.or(other.year),
            codec: self.codec.or(other.codec),
            direct_play: self.direct_play.or(other.direct_play),
            min_seeders: self.min_seeders.or(other.min_seeders),
            max_size_gb: self.max_size_gb.or(other.max_size_gb),
            max_bitrate_mbps: self.max_bitrate_mbps.or(other.max_bitrate_mbps),
            collection: self.collection.or(other.collection),
            theater_copy: self.theater_copy.or(other.theater_copy),
        }
    }

    /// The same filter, narrowed to the season about to be watched.
    pub fn for_season(self, season: i32) -> Self {
        Self {
            season: Some(season),
            ..self
        }
    }

    /// The same filter, narrowed to releases that contain `episode`.
    pub fn for_episode(self, episode: i32) -> Self {
        Self {
            episode: (episode > 0).then_some(episode),
            ..self
        }
    }

    pub fn matches(&self, r: &ReleaseOption) -> bool {
        fn ok<T: PartialEq>(want: &Option<T>, have: &T) -> bool {
            want.as_ref().is_none_or(|w| w == have)
        }
        ok(&self.quality, &r.quality)
            && ok(&self.hdr, &r.hdr)
            && ok(&self.dolby_vision, &r.dolby_vision)
            && ok(&self.subtitles, &r.subtitles)
            && ok(&self.voice, &r.voice)
            && ok(&self.language, &r.language)
            // A release with no single season is a pack of several (or the name does not say): it has the season too.
            && self.season.is_none_or(|s| r.season.is_none_or(|have| have == s))
            && self.episode.is_none_or(|e| r.matches_episode(e))
            && ok(&self.tracker, &r.tracker)
            && self.year.is_none_or(|y| r.year == Some(y))
            && self.codec.as_ref().is_none_or(|c| r.codec.as_ref() == Some(c))
            && ok(&self.direct_play, &r.direct_play)
            && self.min_seeders.is_none_or(|n| r.seeders >= n)
            && self.max_size_gb.is_none_or(|g| r.size_bytes <= u64::from(g) * kino_core::GIB_BYTES)
            && self
                .max_bitrate_mbps
                .is_none_or(|m| r.bitrate_kbps.is_none_or(|kbps| kbps <= m.saturating_mul(1000)))
            && ok(&self.collection, &r.collection)
            && ok(&self.theater_copy, &r.theater_copy)
    }

    pub fn active(&self) -> usize {
        [
            self.quality.is_some(),
            self.hdr.is_some(),
            self.dolby_vision.is_some(),
            self.subtitles.is_some(),
            self.voice.is_some(),
            self.language.is_some(),
            self.season.is_some(),
            self.episode.is_some(),
            self.tracker.is_some(),
            self.year.is_some(),
            self.codec.is_some(),
            self.direct_play.is_some(),
            self.min_seeders.is_some(),
            self.max_size_gb.is_some(),
            self.max_bitrate_mbps.is_some(),
            self.collection.is_some(),
            self.theater_copy.is_some(),
        ]
        .iter()
        .filter(|on| **on)
        .count()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReleaseSort {
    #[default]
    Seeders,
    Size,
    Bitrate,
    Name,
    Source,
    Date,
    Watched,
}

impl ReleaseSort {
    pub const ALL: [ReleaseSort; 7] = [
        ReleaseSort::Seeders,
        ReleaseSort::Size,
        ReleaseSort::Bitrate,
        ReleaseSort::Name,
        ReleaseSort::Source,
        ReleaseSort::Date,
        ReleaseSort::Watched,
    ];

    /// Name stored in the profile.
    pub fn key(self) -> &'static str {
        match self {
            ReleaseSort::Seeders => "seeders",
            ReleaseSort::Size => "size",
            ReleaseSort::Bitrate => "bitrate",
            ReleaseSort::Name => "name",
            ReleaseSort::Source => "source",
            ReleaseSort::Date => "date",
            ReleaseSort::Watched => "watched",
        }
    }

    /// The sorting named in the profile; the default one for anything unknown.
    pub fn from_key(key: Option<&str>) -> Self {
        Self::ALL.into_iter().find(|s| Some(s.key()) == key).unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            ReleaseSort::Seeders => "По сидам",
            ReleaseSort::Size => "По размеру",
            ReleaseSort::Bitrate => "По битрейту",
            ReleaseSort::Name => "По названию",
            ReleaseSort::Source => "По источнику",
            ReleaseSort::Date => "По дате",
            ReleaseSort::Watched => "По просмотренным",
        }
    }
}

/// Sorts releases; `watched` are info-hashes the user has played before.
pub fn sort_releases(list: &mut [ReleaseOption], sort: ReleaseSort, watched: &[String]) {
    use std::cmp::Reverse;
    match sort {
        ReleaseSort::Seeders => list.sort_by_key(|r| Reverse(r.seeders)),
        ReleaseSort::Size => list.sort_by_key(|r| Reverse(r.size_bytes)),
        // Highest first; releases with an unknown bitrate go last.
        ReleaseSort::Bitrate => list.sort_by_key(|r| (r.bitrate_kbps.is_none(), Reverse(r.bitrate_kbps))),
        ReleaseSort::Name => list.sort_by_key(|r| r.title.to_lowercase()),
        ReleaseSort::Source => list.sort_by_key(|r| (r.tracker.clone(), Reverse(r.seeders))),
        ReleaseSort::Date => list.sort_by_key(|r| Reverse(r.added.clone())),
        ReleaseSort::Watched => list.sort_by_key(|r| (!watched.contains(&r.infohash), Reverse(r.seeders))),
    }
}

/// Which panel of the picker is open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PickerPanel {
    Filter,
    Sort,
}

/// Distinct values of a field, for the filter options.
fn distinct<T: Ord + Clone>(list: &[ReleaseOption], f: impl Fn(&ReleaseOption) -> Option<T>) -> Vec<T> {
    let mut v: Vec<T> = list.iter().filter_map(f).collect();
    v.sort();
    v.dedup();
    v
}

/// Release picker shown after "Смотреть" (when nothing is remembered) or "Сменить".
#[component]
pub fn ReleasePicker(
    heading: String,
    releases: Vec<ReleaseOption>,
    /// The remembered release; shown on top and marked.
    chosen: Option<String>,
    /// Releases the user has played before.
    watched: Vec<String>,
    filter: ReleaseFilter,
    sort: ReleaseSort,
    panel: Option<PickerPanel>,
    /// Marks the list as sample data.
    mock: bool,
    /// A line under the heading, e.g. that the default filters were relaxed.
    note: Option<String>,
    /// True for native desktop/mobile players that decode MKV/HEVC/AC3/DTS without transcoding.
    #[props(default)]
    native_player: bool,
    /// Number of episodes in the active season (used to offer episode chips in Filters).
    #[props(default)]
    episode_count: Option<i32>,
    /// Active or ready server preloads matching this title/season (matched by infohash).
    #[props(default)]
    preloads: Vec<PreloadItem>,
    /// Active season number (> 0 for TV) used to check per-episode readiness cleanly.
    #[props(default)]
    picker_season: i32,
    /// When true, picking a release queues a server download instead of starting playback.
    #[props(default)]
    download_only: bool,
    on_filter: EventHandler<ReleaseFilter>,
    on_sort: EventHandler<ReleaseSort>,
    on_panel: EventHandler<Option<PickerPanel>>,
    on_pick: EventHandler<ReleaseOption>,
    on_preload: EventHandler<ReleaseOption>,
    #[props(default)] on_cancel_preload: Option<EventHandler<i64>>,
    on_close: EventHandler<()>,
) -> Element {
    let total = releases.len();
    let mut qualities = distinct(&releases, |r| Some(r.quality.clone()));
    qualities.sort_by_key(|q| std::cmp::Reverse(quality_rank(q)));

    let mut shown: Vec<ReleaseOption> = releases.iter().filter(|r| filter.matches(r)).cloned().collect();
    sort_releases(&mut shown, sort, &watched);
    let pinned = chosen
        .as_ref()
        .and_then(|h| releases.iter().find(|r| &r.infohash == h))
        .filter(|r| filter.matches(r))
        .cloned();
    shown.retain(|r| Some(&r.infohash) != chosen.as_ref());
    let preload_for = |hash: &str| {
        preloads
            .iter()
            .find(|p| p.infohash.eq_ignore_ascii_case(hash) && p.state != PreloadState::Deleted)
            .cloned()
    };
    let scope_ep = if picker_season > 0 {
        filter.episode.unwrap_or(0)
    } else {
        0
    };
    let is_ready_rel = |r: &ReleaseOption| {
        r.preloaded
            || preload_for(&r.infohash).is_some_and(|p| {
                if picker_season > 0 {
                    p.is_ready_for(MediaKind::Tv, picker_season, scope_ep)
                } else {
                    p.state == PreloadState::Ready
                }
            })
    };
    let (preloaded_top, rest): (Vec<ReleaseOption>, Vec<ReleaseOption>) =
        shown.into_iter().partition(|r| is_ready_rel(r));
    let n_active = filter.active();
    let filter_label = if n_active > 0 {
        format!("Фильтры · {n_active}")
    } else {
        "Фильтры".to_string()
    };
    let tip = use_tip();
    let toggle = move |p: PickerPanel| {
        if panel == Some(p) {
            on_panel.call(None)
        } else {
            on_panel.call(Some(p))
        }
    };
    let shown_count = preloaded_top.len() + rest.len() + usize::from(pinned.is_some());
    let without_hdr = (shown_count == 0 && filter.hdr == Some(true))
        .then(|| ReleaseFilter {
            hdr: None,
            ..filter.clone()
        })
        .filter(|f| releases.iter().any(|r| f.matches(r)));
    let has_preloaded_q = |q: &str| releases.iter().any(|r| is_ready_rel(r) && r.quality == q);
    let f_all = filter.clone();
    let f_dp = filter.clone();
    rsx! {
        div {
            class: "sheet-bg",
            onclick: move |_| {
                tip.hide_all();
                on_close.call(());
            },
            div {
                id: "kino-release-picker",
                class: "sheet release-picker",
                role: "dialog",
                "aria-modal": "true",
                "aria-label": "Выбор раздачи",
                tabindex: -1,
                onmounted: move |_| {
                    let _ = document::eval(r#"
                        const dialog = document.getElementById('kino-release-picker');
                        if (!dialog) return;
                        const opener = document.activeElement;
                        const focusable = () => Array.from(dialog.querySelectorAll(
                            'button, a[href], input, select, textarea, [tabindex]'
                        )).filter(el => el.tabIndex >= 0 && !el.matches(':disabled') && el.getClientRects().length);
                        const focus = el => el.focus({preventScroll: true});
                        const keepFocus = event => {
                            if (event.key !== 'Tab') return;
                            const elements = focusable();
                            const current = elements.indexOf(document.activeElement);
                            if (!elements.length || current < 0 ||
                                (event.shiftKey ? current === 0 : current === elements.length - 1)) {
                                event.preventDefault();
                                focus((event.shiftKey ? elements.at(-1) : elements[0]) || dialog);
                            }
                        };
                        dialog.addEventListener('keydown', keepFocus);
                        const observer = new MutationObserver(() => {
                            if (dialog.isConnected) return;
                            observer.disconnect();
                            if (opener instanceof HTMLElement && opener.isConnected &&
                                document.activeElement === document.body &&
                                !document.querySelector('.player, .sheet-bg')) focus(opener);
                        });
                        observer.observe(document.body, {childList: true, subtree: true});
                        focus(dialog.querySelector('.sheet-close') || dialog);
                    "#);
                },
                onscroll: move |_| clear_active_tooltip(),
                onclick: move |e| e.stop_propagation(),
                onkeydown: move |e| {
                    if e.key() == Key::Escape {
                        e.stop_propagation();
                        tip.hide_all();
                        on_close.call(());
                    }
                },
                div { class: "sheet-handle-wrap", "aria-hidden": "true",
                    span { class: "sheet-handle" }
                }
                div { class: "sheet-head release-picker-head",
                    h3 {
                        button {
                            class: "sheet-to-top",
                            r#type: "button",
                            "aria-label": "К началу списка раздач",
                            onclick: move |_| {
                                tip.hide_all();
                                let _ = document::eval("document.getElementById('kino-release-picker')?.scrollTo(0, 0);");
                            },
                            span {
                                if download_only {
                                    if let Some(ep) = filter.episode {
                                        "Скачать {ep} серию на сервер"
                                    } else {
                                        "Скачать на сервер"
                                    }
                                } else {
                                    "Выбор раздачи"
                                }
                                if mock { span { class: "mock", "примеры" } }
                            }
                            Icon { svg: icons::CHEV_D, class: "ic xs rot muted" }
                        }
                    }
                    button {
                        class: "sheet-close",
                        "aria-label": "Закрыть",
                        onmounted: move |e| tip.mount(0, e.data()),
                        onmouseenter: move |_| tip.show(0, "Закрыть"),
                        onmouseleave: move |_| tip.hide(0),
                        onmousedown: move |_| tip.hide(0),
                        onclick: move |_| on_close.call(()),
                        Icon { svg: icons::CLOSE, class: "ic sm" }
                    }
                }
                div { class: "hint release-picker-context", "{heading}" }
                if let Some(n) = &note { div { class: "hint note", "{n}" } }
                div { class: "picker-toolbar",
                    if qualities.len() > 1 {
                        button {
                            class: if filter.quality.is_none() { "chip sm active" } else { "chip sm" },
                            onclick: move |_| on_filter.call(ReleaseFilter { quality: None, ..f_all.clone() }),
                            "Все"
                        }
                        for (q_idx, q) in qualities.iter().take(4).cloned().enumerate() {
                            {
                                let active = filter.quality.as_deref() == Some(q.as_str());
                                let f_q = filter.clone();
                                let q_val = q.clone();
                                let q_has_srv = has_preloaded_q(&q);
                                let q_slot = 10 + q_idx as u32;
                                rsx! {
                                    button {
                                        key: "q-{q}",
                                        class: if active { "chip sm active" } else { "chip sm" },
                                        onclick: move |_| {
                                            let next = if active { None } else { Some(q_val.clone()) };
                                            on_filter.call(ReleaseFilter { quality: next, ..f_q.clone() });
                                        },
                                        if q_has_srv {
                                            span {
                                                class: "hot-dot",
                                                onmounted: move |e| tip.mount(q_slot, e.data()),
                                                onmouseenter: move |_| tip.show(q_slot, "Есть скачанный файл на сервере"),
                                                onmouseleave: move |_| tip.hide(q_slot),
                                            }
                                        }
                                        "{quality_short(&q)}"
                                    }
                                }
                            }
                        }
                    }
                    if !native_player {
                        button {
                            class: if filter.direct_play == Some(true) { "chip sm accent" } else { "chip sm" },
                            onclick: move |_| {
                                let next = if f_dp.direct_play == Some(true) { None } else { Some(true) };
                                on_filter.call(ReleaseFilter { direct_play: next, ..f_dp.clone() });
                            },
                            Icon { svg: icons::BOLT, class: "ic xs" }
                            "Играет сразу"
                        }
                    }
                    if let Some(ep) = filter.episode {
                        {
                            let f_ep = filter.clone();
                            let ep_tip = format!("Показываются раздачи с {ep} серией — нажмите, чтобы показать все");
                            rsx! {
                                button {
                                    class: "chip sm active",
                                    onmounted: move |e| tip.mount(1, e.data()),
                                    onmouseenter: move |_| tip.show(1, ep_tip.clone()),
                                    onmouseleave: move |_| tip.hide(1),
                                    onmousedown: move |_| tip.hide(1),
                                    onclick: move |_| on_filter.call(ReleaseFilter { episode: None, ..f_ep.clone() }),
                                    "Серия {ep} ×"
                                }
                            }
                        }
                    }
                    button {
                        class: if panel == Some(PickerPanel::Filter) || n_active > 0 { "chip sm active" } else { "chip sm" },
                        onclick: move |_| toggle(PickerPanel::Filter),
                        Icon { svg: icons::FILTER, class: "ic xs" }
                        "{filter_label}"
                    }
                    button {
                        class: if panel == Some(PickerPanel::Sort) { "chip sm active" } else { "chip sm" },
                        onclick: move |_| toggle(PickerPanel::Sort),
                        Icon { svg: icons::SORT, class: "ic xs" }
                        "{sort.label()}"
                    }
                    span { class: "count", "{shown_count} из {total}" }
                }
                match panel {
                    Some(PickerPanel::Filter) => rsx! { FilterPanel { releases: releases.clone(), filter: filter.clone(), native_player, episode_count, on_filter } },
                    Some(PickerPanel::Sort) => rsx! {
                        div { class: "filter-drawer sort-drawer",
                            for s in ReleaseSort::ALL {
                                button {
                                    class: if s == sort { "opt on" } else { "opt" },
                                    onclick: move |_| { on_sort.call(s); on_panel.call(None); },
                                    span { "{s.label()}" }
                                    if s == sort { Icon { svg: icons::CHECK, class: "ic sm" } }
                                }
                            }
                        }
                    },
                    None => rsx! {},
                }
                div { class: "rel-list",
                    if pinned.as_ref().is_some_and(is_ready_rel) {
                        if let Some(r) = &pinned {
                            {
                                let dl = preload_for(&r.infohash);
                                rsx! {
                                    ReleaseRow {
                                        key: "pinned-{r.infohash}",
                                        release: r.clone(),
                                        chosen: true,
                                        watched: true,
                                        native_player,
                                        preload: dl,
                                        scope_season: picker_season,
                                        scope_episode: scope_ep,
                                        download_only,
                                        on_pick,
                                        on_preload,
                                        on_cancel_preload,
                                    }
                                }
                            }
                        }
                        for r in preloaded_top {
                            {
                                let dl = preload_for(&r.infohash);
                                rsx! {
                                    ReleaseRow {
                                        key: "{r.infohash}",
                                        watched: watched.contains(&r.infohash),
                                        release: r,
                                        chosen: false,
                                        native_player,
                                        preload: dl,
                                        scope_season: picker_season,
                                        scope_episode: scope_ep,
                                        download_only,
                                        on_pick,
                                        on_preload,
                                        on_cancel_preload,
                                    }
                                }
                            }
                        }
                    } else {
                        for r in preloaded_top {
                            {
                                let dl = preload_for(&r.infohash);
                                rsx! {
                                    ReleaseRow {
                                        key: "{r.infohash}",
                                        watched: watched.contains(&r.infohash),
                                        release: r,
                                        chosen: false,
                                        native_player,
                                        preload: dl,
                                        scope_season: picker_season,
                                        scope_episode: scope_ep,
                                        download_only,
                                        on_pick,
                                        on_preload,
                                        on_cancel_preload,
                                    }
                                }
                            }
                        }
                        if let Some(r) = pinned {
                            {
                                let dl = preload_for(&r.infohash);
                                rsx! {
                                    ReleaseRow {
                                        key: "pinned-{r.infohash}",
                                        release: r,
                                        chosen: true,
                                        watched: true,
                                        native_player,
                                        preload: dl,
                                        scope_season: picker_season,
                                        scope_episode: scope_ep,
                                        download_only,
                                        on_pick,
                                        on_preload,
                                        on_cancel_preload,
                                    }
                                }
                            }
                        }
                    }
                    for r in rest {
                        {
                            let dl = preload_for(&r.infohash);
                            rsx! {
                                ReleaseRow {
                                    key: "{r.infohash}",
                                    watched: watched.contains(&r.infohash),
                                    release: r,
                                    chosen: false,
                                    native_player,
                                    preload: dl,
                                    scope_season: picker_season,
                                    scope_episode: scope_ep,
                                    download_only,
                                    on_pick,
                                    on_preload,
                                    on_cancel_preload,
                                }
                            }
                        }
                    }
                    if shown_count == 0 {
                        if let Some(f) = without_hdr {
                            p { class: "muted rel-empty",
                                "С выбранными фильтрами раздач с HDR нет. "
                                button { class: "link", onclick: move |_| on_filter.call(f.clone()), "Снять требование HDR" }
                            }
                        } else if let Some(lang) = filter.language.clone() {
                            {
                                let f_nolang = ReleaseFilter { language: None, ..filter.clone() };
                                let f_noep = ReleaseFilter { episode: None, ..filter.clone() };
                                rsx! {
                                    p { class: "muted rel-empty",
                                        "В озвучке «{lang}» подходящих раздач не найдено (всего: {total}). "
                                        button { class: "link", onclick: move |_| on_filter.call(f_nolang.clone()), "Показать на всех языках" }
                                        if filter.episode.is_some() {
                                            " · "
                                            button { class: "link", onclick: move |_| on_filter.call(f_noep.clone()), "Показать для всех серий" }
                                        }
                                        if n_active > 1 {
                                            " · "
                                            button { class: "link", onclick: move |_| on_filter.call(ReleaseFilter::default()), "Сбросить фильтры" }
                                        }
                                    }
                                }
                            }
                        } else {
                            {
                                let f_noep = ReleaseFilter { episode: None, ..filter.clone() };
                                rsx! {
                                    p { class: "muted rel-empty",
                                        "Под фильтр ничего не подходит. "
                                        if filter.episode.is_some() {
                                            button { class: "link", onclick: move |_| on_filter.call(f_noep.clone()), "Показать для всех серий" }
                                            if n_active > 1 { " · " }
                                        }
                                        if filter.episode.is_none() || n_active > 1 {
                                            button { class: "link", onclick: move |_| on_filter.call(ReleaseFilter::default()), "Сбросить фильтры" }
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
}

#[component]
fn FilterPanel(
    releases: Vec<ReleaseOption>,
    filter: ReleaseFilter,
    #[props(default)] native_player: bool,
    #[props(default)] episode_count: Option<i32>,
    on_filter: EventHandler<ReleaseFilter>,
) -> Element {
    let mut qualities = distinct(&releases, |r| Some(r.quality.clone()));
    qualities.sort_by_key(|q| std::cmp::Reverse(quality_rank(q)));
    let voices = distinct(&releases, |r| Some(r.voice.clone()));
    let languages = distinct(&releases, |r| Some(r.language.clone()));
    let seasons = distinct(&releases, |r| r.season);
    let trackers = distinct(&releases, |r| Some(r.tracker.clone()));
    let years = distinct(&releases, |r| r.year);
    let codecs = distinct(&releases, |r| r.codec.clone());
    let max_in_releases = releases
        .iter()
        .filter(|r| filter.season.is_none_or(|s| r.season.is_none() || r.season == Some(s)))
        .filter_map(|r| r.episode_range().map(|(_, b)| b))
        .max()
        .unwrap_or(0);
    let max_ep = episode_count
        .unwrap_or(0)
        .max(max_in_releases)
        .max(filter.episode.unwrap_or(0));
    let show_episodes = filter.episode.is_some() || episode_count.is_some_and(|c| c > 1) || max_in_releases > 0;
    let set = move |f: ReleaseFilter| on_filter.call(f);
    let f = filter.clone();
    let flag_label = |v: Option<bool>, pos: &'static str, neg: &'static str| -> &'static str {
        if v == Some(false) {
            neg
        } else {
            pos
        }
    };
    let toggle_flag = |v: Option<bool>| -> Option<bool> {
        if v.is_some() {
            None
        } else {
            Some(true)
        }
    };
    rsx! {
        div { class: "filter-drawer",
            if filter.active() > 0 {
                div { class: "filter-reset-row",
                    button { class: "link", onclick: move |_| set(ReleaseFilter::default()), "Сбросить все фильтры" }
                }
            }
            if qualities.len() > 1 || f.quality.is_some() {
                FilterRow { name: "Качество", any: "Любое",
                    options: qualities, selected: f.quality.clone(),
                    on_select: { let f = f.clone(); move |v: Option<String>| set(ReleaseFilter { quality: v, ..f.clone() }) } }
            }
            div { class: "f-row",
                div { class: "f-lbl", "Параметры" }
                div { class: "f-opts",
                    button {
                        class: if f.hdr.is_some() { "chip sm active" } else { "chip sm" },
                        onclick: { let f = f.clone(); move |_| set(ReleaseFilter { hdr: toggle_flag(f.hdr), ..f.clone() }) },
                        "{flag_label(f.hdr, \"HDR\", \"Без HDR\")}"
                    }
                    button {
                        class: if f.dolby_vision.is_some() { "chip sm active" } else { "chip sm" },
                        onclick: { let f = f.clone(); move |_| set(ReleaseFilter { dolby_vision: toggle_flag(f.dolby_vision), ..f.clone() }) },
                        "{flag_label(f.dolby_vision, \"Dolby Vision\", \"Без DV\")}"
                    }
                    button {
                        class: if f.subtitles.is_some() { "chip sm active" } else { "chip sm" },
                        onclick: { let f = f.clone(); move |_| set(ReleaseFilter { subtitles: toggle_flag(f.subtitles), ..f.clone() }) },
                        "{flag_label(f.subtitles, \"Субтитры\", \"Без субтитров\")}"
                    }
                    if !native_player {
                        button {
                            class: if f.direct_play.is_some() { "chip sm active" } else { "chip sm" },
                            onclick: { let f = f.clone(); move |_| set(ReleaseFilter { direct_play: toggle_flag(f.direct_play), ..f.clone() }) },
                            "{flag_label(f.direct_play, \"Без перекодирования\", \"С перекодированием\")}"
                        }
                    }
                    if releases.iter().any(|r| r.collection) || f.collection.is_some() {
                        button {
                            class: if f.collection == Some(false) { "chip sm active" } else { "chip sm" },
                            onclick: {
                                let f = f.clone();
                                move |_| set(ReleaseFilter { collection: (f.collection != Some(false)).then_some(false), ..f.clone() })
                            },
                            "Без сборников"
                        }
                    }
                    if releases.iter().any(|r| r.theater_copy) || f.theater_copy.is_some() {
                        button {
                            class: if f.theater_copy == Some(false) { "chip sm active" } else { "chip sm" },
                            onclick: {
                                let f = f.clone();
                                move |_| set(ReleaseFilter { theater_copy: (f.theater_copy != Some(false)).then_some(false), ..f.clone() })
                            },
                            "Без экранки (TS)"
                        }
                    }
                }
            }
            if voices.len() > 1 || f.voice.is_some() {
                FilterRow { name: "Перевод", any: "Любой",
                    options: voices, selected: f.voice.clone(),
                    on_select: { let f = f.clone(); move |v: Option<String>| set(ReleaseFilter { voice: v, ..f.clone() }) } }
            }
            if languages.len() > 1 || f.language.is_some() {
                FilterRow { name: "Язык", any: "Любой",
                    options: languages, selected: f.language.clone(),
                    on_select: { let f = f.clone(); move |v: Option<String>| set(ReleaseFilter { language: v, ..f.clone() }) } }
            }
            if seasons.len() > 1 || f.season.is_some() {
                FilterRow { name: "Сезон", any: "Любой",
                    options: seasons.iter().map(|s| s.to_string()).collect::<Vec<_>>(), selected: f.season.map(|s| s.to_string()),
                    on_select: { let f = f.clone(); move |v: Option<String>| set(ReleaseFilter { season: v.and_then(|s| s.parse().ok()), ..f.clone() }) } }
            }
            if show_episodes {
                if (1..=24).contains(&max_ep) {
                    FilterRow { name: "Серия", any: "Любая",
                        options: (1..=max_ep).map(|e| e.to_string()).collect::<Vec<_>>(), selected: f.episode.map(|e| e.to_string()),
                        on_select: { let f = f.clone(); move |v: Option<String>| set(ReleaseFilter { episode: v.and_then(|e| e.parse().ok()), ..f.clone() }) } }
                } else {
                    {
                        let ep_val = f.episode.map(|e| e.to_string()).unwrap_or_default();
                        let quick_eps: Vec<i32> = {
                            let mut v: Vec<i32> = releases
                                .iter()
                                .filter(|r| f.season.is_none_or(|s| r.season.is_none() || r.season == Some(s)))
                                .filter_map(|r| r.episode_range().map(|(_, b)| b))
                                .collect();
                            if let Some(c) = episode_count.filter(|&c| c > 0) {
                                v.push(c);
                            }
                            if let Some(e) = f.episode {
                                v.push(e);
                            }
                            v.sort_unstable();
                            v.dedup();
                            v.into_iter().take(6).collect()
                        };
                        rsx! {
                            div { class: "f-row",
                                div { class: "f-lbl", "Серия" }
                                div { class: "f-opts",
                                    button {
                                        class: if f.episode.is_none() { "chip sm active" } else { "chip sm" },
                                        onclick: { let f = f.clone(); move |_| set(ReleaseFilter { episode: None, ..f.clone() }) },
                                        "Любая"
                                    }
                                    for ep in quick_eps {
                                        {
                                            let f = f.clone();
                                            rsx! {
                                                button {
                                                    key: "ep-{ep}",
                                                    class: if f.episode == Some(ep) { "chip sm active" } else { "chip sm" },
                                                    onclick: move |_| set(ReleaseFilter { episode: Some(ep), ..f.clone() }),
                                                    "{ep}"
                                                }
                                            }
                                        }
                                    }
                                    input {
                                        class: "chip-input",
                                        r#type: "number",
                                        min: "1",
                                        placeholder: "№ серии",
                                        value: "{ep_val}",
                                        oninput: {
                                            let f = f.clone();
                                            move |e: Event<FormData>| {
                                                let parsed = e.value().trim().parse::<i32>().ok().filter(|&n| n > 0);
                                                set(ReleaseFilter { episode: parsed, ..f.clone() });
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            if codecs.len() > 1 || f.codec.is_some() {
                FilterRow { name: "Кодек", any: "Любой",
                    options: CODECS.map(String::from).to_vec(), selected: f.codec.clone(),
                    on_select: { let f = f.clone(); move |v: Option<String>| set(ReleaseFilter { codec: v, ..f.clone() }) } }
            }
            FilterRow { name: "Раздающих", any: "Любое",
                options: SEEDER_STEPS.map(|n| format!("от {n}")).to_vec(), selected: f.min_seeders.map(|n| format!("от {n}")),
                on_select: { let f = f.clone(); move |v: Option<String>| set(ReleaseFilter { min_seeders: v.and_then(|s| s.trim_start_matches("от ").parse().ok()), ..f.clone() }) } }
            FilterRow { name: "Размер", any: "Любой",
                options: SIZE_STEPS.map(|n| format!("до {n} ГБ")).to_vec(), selected: f.max_size_gb.map(|n| format!("до {n} ГБ")),
                on_select: { let f = f.clone(); move |v: Option<String>| set(ReleaseFilter { max_size_gb: v.and_then(|s| s.trim_start_matches("до ").trim_end_matches(" ГБ").parse().ok()), ..f.clone() }) } }
            FilterRow { name: "Битрейт", any: "Любой",
                options: BITRATE_STEPS.map(|n| format!("до {n} Мбит/с")).to_vec(), selected: f.max_bitrate_mbps.map(|n| format!("до {n} Мбит/с")),
                on_select: { let f = f.clone(); move |v: Option<String>| set(ReleaseFilter { max_bitrate_mbps: v.and_then(|s| s.trim_start_matches("до ").trim_end_matches(" Мбит/с").parse().ok()), ..f.clone() }) } }
            if trackers.len() > 1 || f.tracker.is_some() {
                FilterRow { name: "Трекер", any: "Любой",
                    options: trackers, selected: f.tracker.clone(),
                    on_select: { let f = f.clone(); move |v: Option<String>| set(ReleaseFilter { tracker: v, ..f.clone() }) } }
            }
            if years.len() > 1 || f.year.is_some() {
                FilterRow { name: "Год", any: "Любой",
                    options: years.iter().map(|y| y.to_string()).collect::<Vec<_>>(), selected: f.year.map(|y| y.to_string()),
                    on_select: { let f = f.clone(); move |v: Option<String>| set(ReleaseFilter { year: v.and_then(|y| y.parse().ok()), ..f.clone() }) } }
            }
        }
    }
}

/// One filter: a label and chips "Любой / value / value".
#[component]
fn FilterRow(
    name: &'static str,
    any: &'static str,
    options: Vec<String>,
    selected: Option<String>,
    on_select: EventHandler<Option<String>>,
) -> Element {
    rsx! {
        div { class: "f-row",
            div { class: "f-lbl", "{name}" }
            div { class: "f-opts",
                button { class: if selected.is_none() { "chip sm active" } else { "chip sm" }, onclick: move |_| on_select.call(None), "{any}" }
                for o in options {
                    button {
                        class: if selected.as_ref() == Some(&o) { "chip sm active" } else { "chip sm" },
                        onclick: { let v = o.clone(); move |_| on_select.call(Some(v.clone())) },
                        "{o}"
                    }
                }
            }
        }
    }
}

#[component]
fn ReleaseRow(
    release: ReleaseOption,
    chosen: bool,
    watched: bool,
    #[props(default)] native_player: bool,
    #[props(default)] preload: Option<PreloadItem>,
    #[props(default)] scope_season: i32,
    #[props(default)] scope_episode: i32,
    #[props(default)] download_only: bool,
    on_pick: EventHandler<ReleaseOption>,
    on_preload: EventHandler<ReleaseOption>,
    #[props(default)] on_cancel_preload: Option<EventHandler<i64>>,
) -> Element {
    let mut confirm_cancel = use_signal(|| false);
    let tip = use_tip();
    let low = release.seeders < LOW_SEEDS;
    let is_uhd = quality_rank(&release.quality) >= 2160;
    let is_ready = release.preloaded
        || preload.as_ref().is_some_and(|p| {
            if scope_season > 0 {
                p.is_ready_for(MediaKind::Tv, scope_season, scope_episode)
            } else {
                p.state == PreloadState::Ready
            }
        });
    let active_dl: Option<(i64, bool, String, String)> = preload.as_ref().and_then(|p| {
        if is_ready {
            return None;
        }
        if !p.whole_torrent && scope_season > 0 && scope_episode > 0 {
            let ep = p.episode_for(scope_season, scope_episode)?;
            matches!(ep.state, PreloadState::Queued | PreloadState::Downloading).then(|| {
                (
                    p.id,
                    p.can_delete,
                    ep.compact_status_text(p.dl_phase, p.speed_bps),
                    ep.status_text(p.dl_phase, p.speed_bps),
                )
            })
        } else {
            matches!(p.state, PreloadState::Queued | PreloadState::Downloading)
                .then(|| (p.id, p.can_delete, p.compact_status_text(), p.status_text()))
        }
    });
    let q_sub = match (release.dolby_vision, release.hdr, release.codec.as_deref()) {
        (true, true, _) => "DV · HDR",
        (true, false, _) => "DV",
        (false, true, _) => "HDR",
        (false, false, Some(c)) => c,
        _ => "",
    };
    let (a, a_key, b) = (release.clone(), release.clone(), release.clone());
    let added = ru_short_date(&release.added);
    let raw_tip = format!("{} · {added}", release.title);
    let sd_tip = format!("Раздающих: {} · добавлено {added}", release.seeders);
    let br_tip = if release.bitrate_approx {
        "Приблизительно: размер раздачи, делённый на длительность. Включает звук."
    } else {
        "Битрейт видео из названия раздачи"
    };
    let pre_btn_tip = if low {
        "Мало сидов — лучше скачать заранее на сервер"
    } else if download_only {
        "Скачать на сервер"
    } else {
        "Скачать заранее на сервер"
    };
    rsx! {
        div {
            class: if chosen { "rel-card picked" } else { "rel-card" },
            role: "button",
            tabindex: "0",
            onclick: move |_| {
                tip.hide_all();
                on_pick.call(a.clone());
            },
            onkeydown: move |e: Event<KeyboardData>| {
                if matches!(e.key(), Key::Enter) || matches!(e.key(), Key::Character(ref ch) if ch == " ") {
                    e.prevent_default();
                    on_pick.call(a_key.clone());
                }
            },
            div { class: if is_uhd { "q-box uhd" } else { "q-box" },
                b { "{quality_short(&release.quality)}" }
                if !q_sub.is_empty() { small { "{q_sub}" } }
            }
            div { class: "rel-main",
                div { class: "rel-voice",
                    strong { "{release.voice}" }
                    if is_ready {
                        span {
                            class: "tag srv",
                            onmounted: move |e| tip.mount(0, e.data()),
                            onmouseenter: move |_| tip.show(0, "Файл уже скачан на сервер и запускается мгновенно"),
                            onmouseleave: move |_| tip.hide(0),
                            Icon { svg: icons::DOWNLOAD, class: "ic xs" }
                            "Скачан"
                        }
                    } else if let Some((_, _, compact_lbl, status_tip)) = active_dl.as_ref() {
                        {
                            let st_tip = status_tip.clone();
                            rsx! {
                                span {
                                    class: "tag acc",
                                    onmounted: move |e| tip.mount(0, e.data()),
                                    onmouseenter: move |_| tip.show(0, st_tip.clone()),
                                    onmouseleave: move |_| tip.hide(0),
                                    "{compact_lbl}"
                                }
                            }
                        }
                    }
                    if chosen {
                        span { class: "tag acc", "Ваша раздача" }
                    } else if watched {
                        span { class: "tag ok", "Смотрели" }
                    }
                    if !release.picked_by.is_empty() {
                        {
                            let cnt = release.picked_by.len();
                            let picked_tip = format!("Выбрали участники: {}", release.picked_by.join(", "));
                            rsx! {
                                span {
                                    class: "tag acc",
                                    onmounted: move |e| tip.mount(1, e.data()),
                                    onmouseenter: move |_| tip.show(1, picked_tip.clone()),
                                    onmouseleave: move |_| tip.hide(1),
                                    Icon { svg: icons::USERS, class: "ic xs" }
                                    "{cnt}"
                                }
                            }
                        }
                    }
                    if release.direct_play || native_player {
                        span { class: "tag ok",
                            Icon { svg: icons::BOLT, class: "ic xs" }
                            "Играет сразу"
                        }
                    } else if release.codec.is_some() || release.hdr {
                        // Known to need the server's help; unknown codecs are not guessed.
                        span { class: "tag warn", "Перекодируется" }
                    }
                    if release.subtitles {
                        span { class: "tag", "Субтитры" }
                    }
                    if release.theater_copy {
                        span {
                            class: "tag warn",
                            onmounted: move |e| tip.mount(7, e.data()),
                            onmouseenter: move |_| tip.show(7, "Экранка — запись из кинотеатра (TS / CamRip)"),
                            onmouseleave: move |_| tip.hide(7),
                            "Экранка"
                        }
                    }
                    if release.collection {
                        span {
                            class: "tag warn",
                            onmounted: move |e| tip.mount(2, e.data()),
                            onmouseenter: move |_| tip.show(2, "В раздаче несколько фильмов — размер указан за весь сборник"),
                            onmouseleave: move |_| tip.hide(2),
                            "Сборник"
                        }
                    }
                    if let Some(ep_tag) = release.episode_tag() {
                        span { class: "tag", "{ep_tag}" }
                    }
                    span { class: "tag", "{release.tracker}" }
                }
                div {
                    class: "rel-raw",
                    onmounted: move |e| tip.mount(3, e.data()),
                    onmouseenter: move |_| tip.show(3, raw_tip.clone()),
                    onmouseleave: move |_| tip.hide(3),
                    "{release.title}"
                }
            }
            div { class: "pre-slot",
                // Let the focused button generate its own click without activating the release row.
                onkeydown: move |e: Event<KeyboardData>| {
                    if matches!(e.key(), Key::Enter) || matches!(e.key(), Key::Character(ref ch) if ch == " ") {
                        e.stop_propagation();
                    }
                },
                if is_ready {
                    span {
                        class: "pre-btn done",
                        onmounted: move |e| tip.mount(4, e.data()),
                        onmouseenter: move |_| tip.show(4, "Файл уже скачан на сервер"),
                        onmouseleave: move |_| tip.hide(4),
                        Icon { svg: icons::CHECK, class: "ic sm" }
                        "Скачан"
                    }
                } else if let Some((dl_id, can_cancel, compact_lbl, _)) = active_dl {
                    if let Some(on_cancel) = on_cancel_preload.filter(|_| can_cancel) {
                        {
                            let status_lbl = compact_lbl;
                            let cancel_tip = if confirm_cancel() {
                                "Нажмите ещё раз, чтобы отменить загрузку"
                            } else {
                                "Нажмите, чтобы отменить загрузку"
                            };
                            rsx! {
                                button {
                                    class: if confirm_cancel() { "pre-btn cancel-confirm" } else { "pre-btn active" },
                                    onmounted: move |e| tip.mount(4, e.data()),
                                    onmouseenter: move |_| tip.show(4, cancel_tip),
                                    onmouseleave: move |_| tip.hide(4),
                                    onmousedown: move |_| tip.hide(4),
                                    onblur: move |_| confirm_cancel.set(false),
                                    onclick: move |e| {
                                        e.stop_propagation();
                                        if *confirm_cancel.peek() {
                                            confirm_cancel.set(false);
                                            on_cancel.call(dl_id);
                                        } else {
                                            confirm_cancel.set(true);
                                        }
                                    },
                                    if confirm_cancel() {
                                        Icon { svg: icons::CLOSE, class: "ic xs" }
                                        "Отменить?"
                                    } else {
                                        "{status_lbl}"
                                    }
                                }
                            }
                        }
                    } else {
                        span { class: "pre-btn active", "{compact_lbl}" }
                    }
                } else {
                    button {
                        class: if low { "pre-btn recommend" } else { "pre-btn" },
                        onmounted: move |e| tip.mount(4, e.data()),
                        onmouseenter: move |_| tip.show(4, pre_btn_tip),
                        onmouseleave: move |_| tip.hide(4),
                        onmousedown: move |_| tip.hide(4),
                        onclick: move |e| {
                            e.stop_propagation();
                            on_preload.call(b.clone());
                        },
                        Icon { svg: icons::DOWNLOAD, class: "ic sm" }
                        if download_only { "Скачать" } else { "Заранее" }
                    }
                }
            }
            div { class: "rel-metrics",
                div { class: "sz", "{human_size(release.size_bytes)}" }
                if let Some(kbps) = release.bitrate_kbps {
                    div {
                        class: "br",
                        onmounted: move |e| tip.mount(5, e.data()),
                        onmouseenter: move |_| tip.show(5, br_tip),
                        onmouseleave: move |_| tip.hide(5),
                        if release.bitrate_approx { "≈ " }
                        "{format_bitrate(kbps)}"
                    }
                }
                div {
                    class: if low { "sd low" } else { "sd ok" },
                    onmounted: move |e| tip.mount(6, e.data()),
                    onmouseenter: move |_| tip.show(6, sd_tip.clone()),
                    onmouseleave: move |_| tip.hide(6),
                    span { class: "sig-wrap", "aria-hidden": "true", dangerous_inner_html: seeder_signal(release.seeders) }
                    span { "{release.seeders}" }
                }
            }
        }
    }
}

/// `2024-03-08` → "08.03.24".
fn ru_short_date(d: &str) -> String {
    let p: Vec<&str> = d.split('-').collect();
    match p.as_slice() {
        [y, m, day] if y.len() == 4 => format!("{day}.{m}.{}", &y[2..]),
        _ => d.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kino_core::{MediaKind, TitleSummary};

    fn title() -> TitleSummary {
        TitleSummary {
            kind: MediaKind::Tv,
            tmdb_id: 1,
            title: "Т".into(),
            original_title: None,
            year: Some(2008),
            poster_path: None,
            backdrop_path: None,
            rating: None,
            overview: None,
            user_rating: None,
            user_status: None,
            peers: vec![],
            preloaded: false,
        }
    }

    #[test]
    fn filter_and_sort() {
        let all = mock_releases(&title(), Some(2));
        let f = ReleaseFilter {
            quality: Some("2160p".into()),
            hdr: Some(true),
            ..Default::default()
        };
        assert_eq!(f.active(), 2);
        let mut hits: Vec<_> = all.iter().filter(|r| f.matches(r)).cloned().collect();
        assert!(hits.iter().all(|r| r.quality == "2160p" && r.hdr));
        sort_releases(&mut hits, ReleaseSort::Size, &[]);
        assert!(hits.windows(2).all(|w| w[0].size_bytes >= w[1].size_bytes));

        let mut by_rate = all.clone();
        by_rate[3].bitrate_kbps = None;
        sort_releases(&mut by_rate, ReleaseSort::Bitrate, &[]);
        assert_eq!(by_rate.last().unwrap().bitrate_kbps, None, "unknown goes last");
        let known: Vec<_> = by_rate.iter().filter_map(|r| r.bitrate_kbps).collect();
        assert!(known.windows(2).all(|w| w[0] >= w[1]));

        let mut list = all.clone();
        let watched = vec!["c".repeat(40)];
        sort_releases(&mut list, ReleaseSort::Watched, &watched);
        assert_eq!(list[0].infohash, watched[0]);
        assert!(ReleaseFilter {
            season: Some(3),
            ..Default::default()
        }
        .matches(&all[9]));
        // A season filter keeps that season and packs, and drops other seasons.
        let s2 = ReleaseFilter::default().for_season(2);
        assert!(all.iter().filter(|r| r.season == Some(2)).all(|r| s2.matches(r)));
        assert!(!all.iter().filter(|r| r.season == Some(3)).any(|r| s2.matches(r)));
        let mut pack = all[0].clone();
        pack.season = None;
        assert!(s2.matches(&pack));
        // An episode filter keeps packs that cover the episode and drops partial packs that end earlier.
        let mut partial = all[0].clone();
        partial.episode_start = Some(1);
        partial.episode_end = Some(7);
        let mut complete = all[0].clone();
        complete.episode_start = Some(1);
        complete.episode_end = Some(8);
        let mut ep8_only = all[0].clone();
        ep8_only.episode_start = Some(8);
        ep8_only.episode_end = Some(8);
        let ep8 = ReleaseFilter::default().for_episode(8);
        assert_eq!(ep8.active(), 1);
        assert!(!ep8.matches(&partial));
        assert!(ep8.matches(&complete));
        assert!(ep8.matches(&ep8_only));
        assert!(ep8.matches(&pack));
        // Defaults from the profile become filters; what the user already picked wins over them.
        let prefs = UserPrefs {
            language: Some("Русский".into()),
            codec: Some("H.264".into()),
            min_seeders: Some(50),
            max_size_gb: Some(30),
            max_bitrate_mbps: Some(30),
            hdr: Some(false),
            ..UserPrefs::default()
        };
        let d = ReleaseFilter::from_prefs(&prefs);
        assert_eq!(d.active(), 6);
        let fit: Vec<_> = all.iter().filter(|r| d.matches(r)).collect();
        assert!(!fit.is_empty());
        assert!(fit.iter().all(|r| r.language == "Русский"
            && r.codec.as_deref() == Some("H.264")
            && r.seeders >= 50
            && r.size_bytes <= 30 * kino_core::GIB_BYTES
            && r.bitrate_kbps.is_none_or(|b| b <= 30_000)
            && !r.hdr));

        // Bitrate filter excludes releases over the limit while keeping unknown-bitrate packs.
        let mut over_rate = all[0].clone();
        over_rate.bitrate_kbps = Some(458_000);
        let mut under_rate = all[0].clone();
        under_rate.bitrate_kbps = Some(15_000);
        let mut no_rate = all[0].clone();
        no_rate.bitrate_kbps = None;
        let br_filter = ReleaseFilter {
            max_bitrate_mbps: Some(30),
            ..Default::default()
        };
        assert!(!br_filter.matches(&over_rate));
        assert!(br_filter.matches(&under_rate));
        assert!(br_filter.matches(&no_rate));

        // Collection filter can hide multi-film packs while leaving single releases visible.
        let mut pack_rel = all[0].clone();
        pack_rel.collection = true;
        let hide_cols = ReleaseFilter {
            collection: Some(false),
            ..Default::default()
        };
        assert_eq!(hide_cols.active(), 1);
        assert!(!hide_cols.matches(&pack_rel));
        assert!(hide_cols.matches(&under_rate));
        let mine = ReleaseFilter {
            quality: Some("720p".into()),
            ..Default::default()
        }
        .or(ReleaseFilter::from_prefs(&UserPrefs {
            quality: Some("2160p".into()),
            language: Some("Русский".into()),
            max_bitrate_mbps: Some(30),
            ..UserPrefs::default()
        }));
        assert_eq!(
            (mine.quality.as_deref(), mine.language.as_deref(), mine.max_bitrate_mbps),
            (Some("720p"), Some("Русский"), Some(30))
        );
        assert_eq!(ReleaseSort::from_key(Some("bitrate")), ReleaseSort::Bitrate);
        assert_eq!(ReleaseSort::from_key(Some("nonsense")), ReleaseSort::Seeders);
        assert!(ReleaseSort::ALL
            .iter()
            .all(|s| ReleaseSort::from_key(Some(s.key())) == *s));
        assert_eq!(human_size(28_400_000_000), "26.4 ГБ");
        assert_eq!(human_size(18_006_650_388), "16.8 ГБ");
        assert_eq!(ru_short_date("2024-03-08"), "08.03.24");
    }

    #[test]
    fn preloaded_releases_sort_above_others() {
        let mut all = mock_releases(&title(), None);
        // Mark an item near the bottom as preloaded and confirm partitioning places it first.
        let last_idx = all.len() - 1;
        all[last_idx].preloaded = true;
        let pre_hash = all[last_idx].infohash.clone();
        let (pre, rest): (Vec<_>, Vec<_>) = all.into_iter().partition(|r| r.preloaded);
        assert_eq!(pre.len(), 1);
        assert_eq!(pre[0].infohash, pre_hash);
        assert!(!rest.is_empty());
    }

    #[test]
    fn default_prefs_exclude_theater_copies() {
        let f = ReleaseFilter::from_prefs(&UserPrefs::recommended_defaults());
        assert_eq!(f.theater_copy, Some(false));
        let mut all = mock_releases(&title(), None);
        all[0].theater_copy = true;
        assert!(!f.matches(&all[0]));
        let allow_all = ReleaseFilter {
            theater_copy: None,
            ..f
        };
        assert!(allow_all.matches(&all[0]));
    }
}
