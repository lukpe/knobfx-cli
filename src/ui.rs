//! The full-screen dashboard.

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;

use anyhow::Result;
use chrono::{Local, NaiveDate, Utc};
use cursive::align::HAlign;
use cursive::direction::Direction;
use cursive::event::{Event, EventResult, Key, MouseButton, MouseEvent};
use cursive::style::chart::Fill;
use cursive::style::{ColorKey, ColorStyle, ColorType, Effect, PaletteColor, Style};
use cursive::traits::*;
use cursive::utils::Counter;
use cursive::utils::markup::StyledString;
use cursive::view::{CannotFocus, Finder, ScrollStrategy, ViewWrapper};
use cursive::views::{
    BarStyle, BoxedView, Checkbox, Dialog, DialogFocus, DummyView, EditView, Gauge, HideableView, Layer, LinearLayout,
    OnEventView, PaddedView, Panel, ProgressBar, Row, SelectView, Series, Sparkline, TabView, TextContent, TextView,
    ThemeOverlay, ValueRange,
};
use cursive::{Cursive, Printer, Vec2, menu};

use crate::card::{Card, Kind, Scanned, State, Status, find_cards, status};
use crate::catalog::{Catalog, Fx, Package, Sort, arrange};
use crate::theme::{self, SCHEMES};
use crate::updates::{Check, CheckState, check};
use crate::{install, tilde};

pub struct Options {
    /// `None` asks with a dialog first.
    pub card: Option<Card>,
    /// Given with --card; otherwise cards are searched for.
    pub card_path: Option<PathBuf>,
    pub folder: PathBuf,
    pub sort: Sort,
    pub reverse: bool,
    pub installed_only: bool,
    pub search: String,
    pub yes: bool,
}

struct Model {
    all: Vec<Fx>,
    offline: bool,
    card: Option<Card>,
    scanned: Vec<Scanned>,
    /// One per entry of `all`.
    statuses: Vec<Status>,
    checks: Vec<Check>,
    /// Total and free bytes of the destination.
    disk: Option<(u64, u64)>,
    /// What the list shows: indexes into `all`.
    visible: Vec<usize>,
    selected: usize,
    top: usize,
    sort: Sort,
    reverse: bool,
    installed_only: bool,
    search: String,
}

impl Model {
    fn current(&self) -> Option<usize> {
        self.visible.get(self.selected).copied()
    }

    /// Read the destination again.
    fn rescan(&mut self) {
        self.scanned = self.card.as_ref().map(Card::scan).unwrap_or_default();
        self.statuses = match &self.card {
            Some(card) => self.all.iter().map(|fx| status(fx, card, &self.scanned)).collect(),
            None => vec![Status::default(); self.all.len()],
        };
        self.checks = self.card.as_ref().map(|c| check(&self.all, c, &self.scanned)).unwrap_or_default();
        self.disk = self.card.as_ref().and_then(|c| {
            let stats = fs4::statvfs(&c.root).ok()?;
            Some((stats.total_space(), stats.available_space()))
        });
        self.arrange();
    }

    fn arrange(&mut self) {
        self.visible = arrange(&self.all, self.sort, self.reverse, &self.search);
        if self.installed_only {
            self.visible.retain(|&i| !matches!(self.statuses[i].state, State::Absent | State::Missing));
        }
        self.selected = self.selected.min(self.visible.len().saturating_sub(1));
    }

    /// Show a new order from its first row.
    fn arrange_from_top(&mut self) {
        self.selected = 0;
        self.top = 0;
        self.arrange();
    }

    fn select_entry(&mut self, entry: usize) {
        if !self.visible.contains(&entry) {
            self.search.clear();
            self.installed_only = false;
            self.arrange();
        }
        self.selected = self.visible.iter().position(|&i| i == entry).unwrap_or(0);
    }

    fn updates(&self) -> Vec<usize> {
        (0..self.all.len()).filter(|&i| self.statuses[i].state == State::Update).collect()
    }
}

type Shared = Arc<Mutex<Model>>;

#[derive(Clone, Copy)]
enum Level {
    Info,
    Good,
    Warn,
    Error,
}

#[derive(Clone)]
struct App {
    model: Shared,
    log: TextContent,
    scheme: usize,
    card_path: Option<PathBuf>,
    folder: PathBuf,
    yes: bool,
    /// An install is running.
    busy: Arc<AtomicBool>,
    /// Files are being written to the destination: not a moment to quit.
    copying: Arc<AtomicBool>,
}

impl App {
    fn get(siv: &mut Cursive) -> App {
        siv.user_data::<App>().expect("set in run").clone()
    }

    fn model(&self) -> MutexGuard<'_, Model> {
        self.model.lock().unwrap()
    }

    fn log(&self, level: Level, message: &str) {
        let (tag, color) = match level {
            Level::Info => ("INFO ", &theme::DIM),
            Level::Good => ("DONE ", &theme::ACCENT),
            Level::Warn => ("WARN ", &theme::WARN),
            Level::Error => ("ERROR", &theme::ERR),
        };
        let mut line = StyledString::new();
        if !self.log.get_content().source().is_empty() {
            line.append_plain("\n");
        }
        line.append_styled(format!("{} ", Local::now().format("%H:%M:%S")), dim());
        line.append_styled(tag, bold(color));
        line.append_plain(" ");
        match level {
            Level::Info => line.append_plain(message),
            _ => line.append_styled(message, ColorStyle::front(color)),
        }
        self.log.append(line);
    }
}

fn dim() -> ColorStyle {
    ColorStyle::front(&theme::DIM)
}

fn bold(color: impl Into<ColorType>) -> Style {
    Style::from(ColorStyle::front(color)).combine(Effect::Bold)
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

// ---------------------------------------------------------------------------
// Start

pub fn run(catalog: Catalog, options: Options) {
    let ask = options.card.is_none();
    let mut model = Model {
        statuses: vec![Status::default(); catalog.entries.len()],
        all: catalog.entries,
        offline: catalog.offline,
        card: options.card,
        scanned: Vec::new(),
        checks: Vec::new(),
        disk: None,
        visible: Vec::new(),
        selected: 0,
        top: 0,
        sort: options.sort,
        reverse: options.reverse,
        installed_only: options.installed_only,
        search: options.search,
    };
    model.rescan();
    let app = App {
        model: Arc::new(Mutex::new(model)),
        log: TextContent::new(""),
        scheme: 0,
        card_path: options.card_path,
        folder: options.folder,
        yes: options.yes,
        busy: Arc::default(),
        copying: Arc::default(),
    };
    {
        let m = app.model();
        app.log(Level::Info, &format!("Loaded {} Knob FX from samplemods.com", m.all.len()));
        if m.offline {
            app.log(Level::Warn, "You're offline: this is the last saved catalog");
        }
    }

    let mut siv = cursive::default();
    siv.set_window_title("knobfx-cli");
    siv.set_user_data(app.clone());
    siv.set_theme(SCHEMES[0].theme());
    build_menubar(&mut siv);
    siv.add_fullscreen_layer(dashboard(&app));

    siv.clear_global_callbacks(Event::CtrlChar('c'));
    siv.add_global_callback(Event::CtrlChar('c'), quit);
    siv.add_global_callback('q', quit);
    siv.add_global_callback(Key::F10, Cursive::select_menubar);
    // Background work changes what the live views show.
    siv.set_fps(10);

    after_rescan(&mut siv);
    let _ = siv.focus_name("list");
    if ask {
        choose_destination(&mut siv);
    } else {
        log_destination(&app);
    }
    siv.run();
}

fn quit(siv: &mut Cursive) {
    let app = App::get(siv);
    if app.copying.load(Ordering::Acquire) {
        app.log(Level::Warn, "Still copying. Quit once it's finished, so no plugin is left half done");
    } else {
        siv.quit();
    }
}

/// Hides the less important panels in small windows.
struct Responsive<V> {
    view: V,
    size: Vec2,
}

impl<V: View> Responsive<V> {
    fn fit(&mut self, size: Vec2) {
        if std::mem::replace(&mut self.size, size) == size {
            return;
        }
        for (name, visible) in [
            ("sidebar", size.x >= 90),
            ("shortcuts", size.y >= 33),
            ("filler", size.y < 33),
            ("details", size.x >= 128),
            ("tiles", size.x >= 110 && size.y >= 27),
            ("log", size.y >= 35),
            ("log2", size.y >= 20),
        ] {
            self.view.call_on_name(name, |v: &mut HideableView<BoxedView>| v.set_visible(visible));
        }
    }
}

impl<V: View> ViewWrapper for Responsive<V> {
    cursive::wrap_impl!(self.view: V);

    fn wrap_required_size(&mut self, constraint: Vec2) -> Vec2 {
        self.fit(constraint);
        self.view.required_size(constraint)
    }

    fn wrap_layout(&mut self, size: Vec2) {
        self.fit(size);
        self.view.layout(size);
    }
}

// ---------------------------------------------------------------------------
// Layout

fn card<V: View>(title: &str, view: V) -> Panel<PaddedView<V>> {
    Panel::new(PaddedView::lrtb(1, 1, 0, 0, view)).title(title).title_position(HAlign::Left).title_delimiters(false)
}

/// A part of the layout that `fit` can hide.
fn optional(name: &str, view: impl View) -> impl View {
    HideableView::new(BoxedView::boxed(view)).with_name(name)
}

fn dashboard(app: &App) -> impl View + use<> {
    let model = app.model.clone();
    let mut pages = TabView::new()
        .tab("◈  Catalog", catalog_page(app))
        .tab_live(
            move || {
                let n = model.lock().unwrap().updates().len();
                if n == 0 { "▦  Installed".to_owned() } else { format!("▦  Installed ↑{n}") }
            },
            LinearLayout::vertical()
                .child(card("Plugins in the destination", installed_page(app)).full_screen())
                .child(optional("log2", card("Activity", log_view(app)).fixed_height(7))),
        )
        .tab("≡  Activity", card("Activity", log_view(app)).full_screen());
    let nav = pages.detached_bar();

    let sidebar = LinearLayout::vertical()
        .child(card("Views", nav))
        .child(card("Destination", destination_panel(app)))
        .child(card("Sort by", sort_panel(app)))
        .child(optional("shortcuts", card("Shortcuts", shortcuts()).full_height()))
        .child(optional("filler", DummyView.full_height()))
        .fixed_width(28);

    let root = LinearLayout::vertical().child(Header { model: app.model.clone() }).child(
        LinearLayout::horizontal().child(optional("sidebar", sidebar)).child(pages.with_name("pages").full_screen()),
    );

    // Dialogs and menus use a lighter color; the dashboard sits on the background itself.
    let themed = ThemeOverlay::new(Layer::new(Responsive { view: root.full_screen(), size: Vec2::zero() }), |theme| {
        theme.palette[PaletteColor::View] = theme.palette[PaletteColor::Background];
    });

    // These only work while no dialog is open, and a text field gets its keys first.
    OnEventView::new(themed)
        .on_event('1', |s| show_page(s, 0))
        .on_event('2', |s| show_page(s, 1))
        .on_event('3', |s| show_page(s, 2))
        .on_event('c', |s| {
            rescan(s);
            show_page(s, 1);
        })
        .on_event('d', install_selected)
        .on_event('u', install_selected)
        .on_event(' ', install_selected)
        .on_event('a', update_all)
        .on_event('x', remove_selected)
        .on_event('o', open_selected)
        .on_event('s', |s| {
            let next = App::get(s).model().sort.next();
            set_sort(s, next);
        })
        .on_event('r', reverse)
        .on_event('i', toggle_installed)
        .on_event('t', choose_destination)
        .on_event('T', next_scheme)
        .on_event('m', Cursive::select_menubar)
        .on_event('/', |s| {
            show_page(s, 0);
            let _ = s.focus_name("search");
        })
        .on_event(Key::Esc, |s| {
            set_search(s, "");
            s.call_on_name("search", |v: &mut EditView| {
                v.set_content("");
            });
            show_page(s, 0);
        })
}

fn catalog_page(app: &App) -> impl View + use<> {
    let model = app.model.clone();
    let position = TextView::live(move || {
        let m = model.lock().unwrap();
        let at = if m.visible.is_empty() { 0 } else { m.selected + 1 };
        let only = if m.installed_only { " · installed only" } else { "" };
        StyledString::styled(format!("{at}/{}{only}", m.visible.len()), dim())
    })
    .no_wrap();
    let search = EditView::new()
        .content(app.model().search.clone())
        .filler(" ")
        .on_edit(|s, text, _| set_search(s, text))
        .on_submit(|s, _| {
            let _ = s.focus_name("list");
        })
        .with_name("search")
        .fixed_width(24);
    let bar = LinearLayout::horizontal()
        .child(TextView::new(StyledString::styled("/ ", bold(&theme::ACCENT2))))
        .child(search)
        .child(TextView::new("  "))
        .child(position);
    let list =
        LinearLayout::vertical().child(bar).child(FxList { model: app.model.clone() }.with_name("list").full_screen());

    let model = app.model.clone();
    let details = TextView::live(move || {
        let m = model.lock().unwrap();
        m.current().map(|i| describe(&m, i)).unwrap_or_default()
    });

    LinearLayout::vertical()
        .child(optional("tiles", tiles(app)))
        .child(
            LinearLayout::horizontal()
                .child(card("Knob FX", list).full_screen())
                .child(optional("details", card("Details", details.full_height()).fixed_width(46))),
        )
        .child(optional("log", card("Activity", log_view(app)).fixed_height(7)))
}

fn log_view(app: &App) -> impl View + use<> {
    TextView::new_with_content(app.log.clone())
        .no_wrap()
        .scrollable()
        .show_scrollbars(false)
        .scroll_strategy(ScrollStrategy::StickToBottom)
        .full_screen()
}

fn installed_page(app: &App) -> impl View + use<> {
    let model = app.model.clone();
    let summary = TextView::live(move || {
        let m = model.lock().unwrap();
        let ups = m.checks.iter().filter(|c| c.state == CheckState::Update).count();
        if m.card.is_none() {
            StyledString::styled("No destination. Press t to choose one.", ColorStyle::front(&theme::WARN))
        } else if m.checks.is_empty() {
            StyledString::styled("No plugins here yet.", dim())
        } else if ups > 0 {
            let text = format!(
                "{ups} of {} can be updated. Enter updates one, a updates all.",
                plural(m.checks.len(), "plugin")
            );
            StyledString::styled(text, ColorStyle::front(&theme::WARN))
        } else {
            StyledString::styled(format!("{}, nothing to update.", plural(m.checks.len(), "plugin")), dim())
        }
    });
    let rows = SelectView::<usize>::new()
        .on_select(|s, _| after_rescan(s))
        .on_submit(|s, &row: &usize| {
            let app = App::get(s);
            let Some(check) = app.model().checks.get(row).cloned() else { return };
            let Some(entry) = check.entry else {
                app.log(Level::Info, &format!("{} isn't in the catalog, so there's nothing to show", check.name));
                return;
            };
            if check.state == CheckState::Update {
                start(s, vec![entry]);
            } else {
                select_entry(s, entry);
                details_dialog(s);
            }
        })
        .with_name("checks")
        .scrollable()
        .full_screen();
    LinearLayout::vertical().child(summary).child(DummyView).child(rows)
}

/// The selected row has no colors of its own, as they would break up the highlight.
fn check_row(c: &Check, selected: bool) -> StyledString {
    let version = |v: &Option<String>| v.as_deref().map_or("?".into(), |v| format!("v{}", v.trim_start_matches('v')));
    let have = version(&c.installed);
    let (text, color): (String, &'static ColorKey) = match c.state {
        CheckState::Update => (format!("↑ {have} → {}", version(&c.latest)), &theme::WARN),
        CheckState::Current => (format!("✓ {have} is the latest"), &theme::OK),
        CheckState::Unknown => (format!("? {have}, can't compare"), &theme::ACCENT2),
        CheckState::Unlisted => (format!("  {have}, not in the catalog"), &theme::DIM),
    };
    if selected {
        return StyledString::plain(format!("{:<26} {text:<30} {}", cut(&c.name, 26), c.folder));
    }
    let mut row = StyledString::plain(format!("{:<26} ", cut(&c.name, 26)));
    row.append_styled(format!("{text:<30} "), ColorStyle::front(color));
    row.append_styled(&c.folder, dim());
    row
}

fn cut(s: &str, n: usize) -> String {
    if s.chars().count() <= n { s.to_owned() } else { s.chars().take(n.saturating_sub(1)).chain(['…']).collect() }
}

fn size(bytes: u64) -> String {
    let gb = bytes as f64 / 1e9;
    if gb >= 1000.0 { format!("{:.1} TB", gb / 1000.0) } else { format!("{gb:.1} GB") }
}

/// Text that follows the model.
fn live<F>(app: &App, f: F) -> TextView
where
    F: Fn(&Model) -> StyledString + Send + Sync + 'static,
{
    let model = app.model.clone();
    TextView::live(move || f(&model.lock().unwrap())).no_wrap()
}

fn destination_panel(app: &App) -> impl View + use<> {
    LinearLayout::vertical()
        .child(live(app, |m| {
            let (name, color) = match &m.card {
                Some(c) if !c.root.is_dir() => ("Disconnected", &theme::ERR),
                Some(c) if c.kind == Kind::Card => ("SD card", &theme::ACCENT),
                Some(_) => ("Local folder", &theme::ACCENT2),
                None => ("None chosen", &theme::ERR),
            };
            let mut text = StyledString::styled("● ", ColorStyle::front(color));
            text.append_plain(name);
            text
        }))
        .child(live(app, |m| {
            let path = m.card.as_ref().map_or("press t".into(), |c| tilde(&c.root));
            // The end of a long path says more than its start.
            let n = path.chars().count();
            let short = if n > 22 { format!("…{}", path.chars().skip(n - 21).collect::<String>()) } else { path };
            StyledString::styled(short, dim())
        }))
}

fn sort_panel(app: &App) -> impl View + use<> {
    let mut rows = LinearLayout::vertical();
    for sort in Sort::ALL {
        rows.add_child(live(app, move |m| {
            if m.sort != sort {
                return StyledString::styled(format!("○ {}", sort.label()), dim());
            }
            let arrow = if m.reverse { "↑" } else { "↓" };
            StyledString::styled(format!("● {} {arrow}", sort.label()), ColorStyle::front(&theme::ACCENT))
        }));
    }
    rows
}

fn shortcuts() -> impl View {
    let key = bold(PaletteColor::TitleSecondary);
    let mut layout = LinearLayout::vertical();
    for (keys, action) in [
        ("↑ ↓", "Move"),
        ("← →", "Page"),
        ("⏎", "Details"),
        ("d", "Download / update"),
        ("a", "Update all"),
        ("x", "Remove"),
        ("o", "Open page"),
        ("/", "Search"),
        ("s r", "Sort, reverse"),
        ("i", "Installed only"),
        ("c", "Check updates"),
        ("t", "Destination"),
        ("T", "Next theme"),
        ("m", "Menu"),
        ("q", "Quit"),
    ] {
        layout.add_child(
            Row::new(StyledString::styled(keys, key), TextView::new(action).no_wrap())
                .label_width(3)
                .label_align(HAlign::Right)
                .gap(2),
        );
    }
    layout
}

fn tiles(app: &App) -> impl View + use<> {
    fn tile(title: &str, value: TextView, trend: TextView, graph: impl View) -> impl View {
        let body = LinearLayout::vertical()
            .child(Row::from_views(value, trend.h_align(HAlign::Right)).gap(1))
            .child(graph.full_screen());
        card(title, body).full_width()
    }
    let m = app.model();
    let today = Utc::now().date_naive();
    let age = |date: &Option<String>| {
        let date = NaiveDate::parse_from_str(date.as_deref()?.get(..10)?, "%Y-%m-%d").ok()?;
        Some((today - date).num_days().max(0))
    };
    const DAYS: i64 = 120;
    let added: Vec<i64> = m.all.iter().filter_map(|f| age(&f.added)).collect();
    let updated: Vec<i64> = m.all.iter().filter_map(|f| age(&f.updated)).collect();
    let recent = |ages: &[i64]| ages.iter().filter(|&&d| d < 7).count();
    let (new, fresh) = (recent(&added), recent(&updated));

    let growth = Series::new();
    growth.extend((0..DAYS).rev().map(|d| added.iter().filter(|&&a| a >= d).count() as f64));
    let activity = Series::new();
    activity.extend((0..DAYS).rev().map(|d| updated.iter().filter(|&&a| a == d).count() as f64));
    let mut by_stars: Vec<&Fx> = m.all.iter().collect();
    by_stars.sort_by_key(|f| f.stars);
    let stars = Series::new();
    stars.extend(by_stars.iter().map(|f| f.stars as f64));
    let total: i64 = by_stars.iter().map(|f| f.stars).sum();
    let count = m.all.len();
    let most = by_stars.last().map_or(String::new(), |f| format!("most: {}", f.stars));
    let today_count = updated.iter().filter(|&&d| d == 0).count();
    drop(m);

    let big = |text: String, color: &'static ColorKey| TextView::new(StyledString::styled(text, bold(color))).no_wrap();
    let small = |text: String| TextView::new(StyledString::styled(text, dim())).no_wrap();
    let range = || ValueRange::auto().include(0.0).cover(1.0).margin(0.1);
    let free = {
        let model = app.model.clone();
        Gauge::live(move || {
            let disk = model.lock().unwrap().disk;
            disk.filter(|d| d.0 > 0).map_or(0.0, |(total, free)| 1.0 - free as f64 / total as f64)
        })
        .fill(Fill::steps([(0.0, &theme::ACCENT), (0.8, &theme::WARN), (0.93, &theme::ERR)]))
        .track(&theme::SURFACE)
        .style(BarStyle::Block)
    };

    LinearLayout::horizontal()
        .child(tile(
            "Catalog",
            big(format!("{count} Knob FX"), &theme::ACCENT),
            small(format!("▲ {new} in 7 days")),
            Sparkline::new(&growth).fill(Fill::horizontal([&theme::ACCENT2, &theme::ACCENT])).range(range()),
        ))
        .child(tile(
            "Releases",
            big(format!("{fresh} this week"), &theme::WARN),
            small(format!("{today_count} today")),
            Sparkline::new(&activity).fill(Fill::by_value([&theme::ACCENT, &theme::WARN, &theme::ERR])).range(range()),
        ))
        .child(tile(
            "GitHub stars",
            big(format!("★ {total}"), &theme::ACCENT2),
            small(most),
            Sparkline::new(&stars).fill(Fill::vertical([&theme::ACCENT2, &theme::ACCENT])).range(range()),
        ))
        .child(tile(
            "Storage",
            live(app, |m| match m.disk {
                Some((_, free)) => StyledString::styled(format!("{} free", size(free)), bold(&theme::ACCENT)),
                None => StyledString::styled("no destination", bold(&theme::ERR)),
            }),
            live(app, |m| StyledString::styled(plural(m.scanned.len(), "plugin"), dim())),
            LinearLayout::vertical().child(DummyView).child(free.fixed_height(1)),
        ))
        .fixed_height(6)
}

/// The title bar.
struct Header {
    model: Shared,
}

impl View for Header {
    fn draw(&self, printer: &Printer) {
        let m = self.model.lock().unwrap();
        let title = "◆ KNOB FX FOR MPC SAMPLE";
        printer.with_effect(Effect::Bold, |p| {
            p.print_filled((1, 0), title, &Fill::horizontal([&theme::ACCENT, &theme::ACCENT2]));
        });
        let updates = m.updates().len();
        let (label, color) = if m.card.is_none() {
            ("▲ NO DESTINATION".to_owned(), &theme::ERR)
        } else if updates > 0 {
            (format!("▲ {}", plural(updates, "UPDATE").to_uppercase()), &theme::WARN)
        } else {
            ("● UP TO DATE".to_owned(), &theme::OK)
        };
        let right = StyledString::styled(label, bold(color));
        let subtitle = if m.offline { "samplemods.com · offline copy" } else { "samplemods.com" };
        let left = title.chars().count() + 3;
        if printer.size.x > left + subtitle.len() + right.width() + 3 {
            printer.with_color(dim(), |p| p.print((left, 0), subtitle));
        }
        printer.print_styled_aligned((0, 0), printer.size.x.saturating_sub(1), HAlign::Right, &right);
    }

    fn required_size(&mut self, constraint: Vec2) -> Vec2 {
        Vec2::new(constraint.x, 1)
    }
}

// ---------------------------------------------------------------------------
// The list

/// What can be done with an entry, or where it stands.
fn badge(fx: &Fx, st: &Status) -> (String, &'static ColorKey) {
    let have = st.have().map(|v| format!(" {v}")).unwrap_or_default();
    let latest = st.latest.as_ref().map(|v| format!("v{v}")).or_else(|| fx.version());
    match st.state {
        State::Installed => (format!("✓ installed{have}"), &theme::OK),
        State::Update => (format!("↑ update{have} → {}", latest.unwrap_or_else(|| "new".into())), &theme::WARN),
        State::Untracked => (format!("● already there{have}"), &theme::ACCENT2),
        State::Missing => ("✗ folder deleted".into(), &theme::ERR),
        State::Absent if fx.price != "free" => (format!("{} · website", fx.price), &theme::DIM),
        State::Absent if fx.downloadable() => {
            (format!("↓ download {}", latest.unwrap_or_default()).trim_end().to_owned(), &theme::DIM)
        }
        State::Absent => ("website only".into(), &theme::DIM),
    }
}

/// The catalog, with two lines per entry.
struct FxList {
    model: Shared,
}

impl FxList {
    fn step(&self, by: isize) -> EventResult {
        let mut m = self.model.lock().unwrap();
        m.selected = m.selected.saturating_add_signed(by).min(m.visible.len().saturating_sub(1));
        EventResult::consumed()
    }
}

/// Entries that fit, remembered for paging.
static PAGE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

impl View for FxList {
    fn layout(&mut self, size: Vec2) {
        let per = (size.y / 2).max(1);
        PAGE.store(per, Ordering::Relaxed);
        let mut m = self.model.lock().unwrap();
        // Keep the selection in view, and no gap at the end.
        let last_top = m.visible.len().saturating_sub(per);
        m.top = m.top.clamp((m.selected + 1).saturating_sub(per), m.selected).min(last_top);
    }

    fn required_size(&mut self, constraint: Vec2) -> Vec2 {
        constraint
    }

    fn draw(&self, printer: &Printer) {
        let m = self.model.lock().unwrap();
        if m.visible.is_empty() {
            let text = if m.installed_only { "Nothing installed matches." } else { "Nothing matches." };
            printer.with_color(dim(), |p| p.print((0, 1), text));
            return;
        }
        let width = printer.size.x;
        let rows = m.visible.iter().enumerate().skip(m.top).take(printer.size.y / 2);
        for (line, (n, &i)) in rows.enumerate() {
            let (fx, y) = (&m.all[i], line * 2);
            let (state, color) = badge(fx, &m.statuses[i]);
            let number = format!("{:>3}  ", n + 1);
            let meta = format!("  ★ {} · {} · ", fx.stars, fx.date());
            let description = cut(&fx.description, width.saturating_sub(6));
            if n == m.selected {
                let back: ColorType = if printer.focused {
                    PaletteColor::Highlight.into()
                } else {
                    PaletteColor::HighlightInactive.into()
                };
                let style = ColorStyle::new(PaletteColor::Background, back);
                printer.with_color(style, |p| {
                    p.print_hline((0, y), width, " ");
                    p.print((0, y), &number);
                    p.with_effect(Effect::Bold, |p| p.print((5, y), &fx.name));
                    p.print((5 + fx.name.chars().count(), y), &format!("{meta}{state}"));
                });
                printer.with_color(ColorStyle::new(PaletteColor::Primary, &theme::SURFACE), |p| {
                    p.print_hline((0, y + 1), width, " ");
                    p.print((5, y + 1), &description);
                });
            } else {
                let mut text = StyledString::styled(number, dim());
                text.append_styled(&fx.name, Style::from(Effect::Bold));
                text.append_styled(meta, dim());
                text.append_styled(state, ColorStyle::front(color));
                printer.print_styled((0, y), &text);
                printer.with_color(ColorStyle::front(&theme::SOFT), |p| p.print((5, y + 1), &description));
            }
        }
    }

    fn take_focus(&mut self, _: Direction) -> Result<EventResult, CannotFocus> {
        Ok(EventResult::consumed())
    }

    fn on_event(&mut self, event: Event) -> EventResult {
        let page = PAGE.load(Ordering::Relaxed) as isize;
        match event {
            Event::Key(Key::Up) | Event::Char('k') => self.step(-1),
            Event::Key(Key::Down) | Event::Char('j') => self.step(1),
            Event::Key(Key::PageUp | Key::Left) => self.step(-page),
            Event::Key(Key::PageDown | Key::Right) => self.step(page),
            Event::Key(Key::Home) | Event::Char('g') => self.step(isize::MIN),
            Event::Key(Key::End) | Event::Char('G') => self.step(isize::MAX),
            Event::Key(Key::Enter) => EventResult::with_cb(details_dialog),
            Event::Mouse { event: MouseEvent::WheelUp, .. } => self.step(-1),
            Event::Mouse { event: MouseEvent::WheelDown, .. } => self.step(1),
            Event::Mouse { offset, position, event: MouseEvent::Press(MouseButton::Left) } => {
                let Some(at) = position.checked_sub(offset) else { return EventResult::Ignored };
                let mut m = self.model.lock().unwrap();
                let row = m.top + at.y / 2;
                if row >= m.visible.len() {
                    return EventResult::Ignored;
                }
                // A second click opens it.
                if std::mem::replace(&mut m.selected, row) == row {
                    return EventResult::with_cb(details_dialog);
                }
                EventResult::consumed()
            }
            _ => EventResult::Ignored,
        }
    }
}

fn describe(m: &Model, i: usize) -> StyledString {
    let (fx, st) = (&m.all[i], &m.statuses[i]);
    let mut text = StyledString::styled(&fx.name, bold(&theme::ACCENT));
    text.append_styled(format!("  by {}\n\n", fx.author), dim());
    text.append_plain(format!("{}\n\n", fx.description));
    let mut fact = |name: &str, value: &str, style: Style| {
        text.append_styled(format!("{name:<10}"), dim());
        text.append_styled(value, style);
        text.append_plain("\n");
    };
    let plain = Style::none();
    let (state, color) = badge(fx, st);
    fact("Status", &state, if st.state == State::Absent { plain } else { ColorStyle::front(color).into() });
    fact("Latest", &fx.version().unwrap_or_else(|| "—".into()), plain);
    fact("Updated", fx.date(), plain);
    fact("Stars", &format!("★ {}", fx.stars), plain);
    fact("Firmware", fx.firmware.as_deref().unwrap_or("—"), plain);
    fact("Price", &fx.price, plain);
    if fx.experimental {
        fact("Tested", "no MPC Sample test on record", ColorStyle::front(&theme::WARN).into());
    }
    if let Some(record) = &st.record {
        fact("Folders", &record.folders.join(", "), plain);
    } else if let Some(folder) = &st.folder {
        fact("Folder", &format!("{folder} (copied by hand)"), plain);
    }
    fact("Page", &fx.page(), plain);
    if let Some(repo) = &fx.repo {
        fact("Source", &format!("https://github.com/{repo}"), plain);
    }
    if let Some(website) = &fx.website {
        fact("Website", website, plain);
    }
    text
}

// ---------------------------------------------------------------------------
// Actions

fn show_page(siv: &mut Cursive, page: usize) {
    siv.call_on_name("pages", |p: &mut TabView| p.set_active(page));
    let _ = siv.focus_name(["list", "checks"].get(page).copied().unwrap_or("pages"));
}

fn set_sort(siv: &mut Cursive, sort: Sort) {
    let app = App::get(siv);
    let mut m = app.model();
    m.sort = sort;
    m.reverse = false;
    m.arrange_from_top();
}

fn reverse(siv: &mut Cursive) {
    let app = App::get(siv);
    let mut m = app.model();
    m.reverse = !m.reverse;
    m.arrange_from_top();
}

fn toggle_installed(siv: &mut Cursive) {
    let app = App::get(siv);
    let mut m = app.model();
    let before = m.current();
    m.installed_only = !m.installed_only;
    m.arrange();
    m.selected = m.visible.iter().position(|&i| Some(i) == before).unwrap_or(0);
}

fn set_search(siv: &mut Cursive, text: &str) {
    let app = App::get(siv);
    let mut m = app.model();
    if m.search != text {
        m.search = text.to_owned();
        m.arrange_from_top();
    }
}

fn select_entry(siv: &mut Cursive, entry: usize) {
    let app = App::get(siv);
    app.model().select_entry(entry);
    let search = app.model().search.clone();
    siv.call_on_name("search", |v: &mut EditView| {
        v.set_content(search);
    });
}

fn next_scheme(siv: &mut Cursive) {
    let next = (App::get(siv).scheme + 1) % SCHEMES.len();
    set_scheme(siv, next);
}

fn set_scheme(siv: &mut Cursive, id: usize) {
    siv.with_user_data(|app: &mut App| app.scheme = id);
    siv.set_theme(SCHEMES[id].theme());
}

/// Read the destination again, and refill what doesn't follow by itself.
fn rescan(siv: &mut Cursive) {
    App::get(siv).model().rescan();
    after_rescan(siv);
}

fn after_rescan(siv: &mut Cursive) {
    let app = App::get(siv);
    siv.call_on_name("checks", |v: &mut SelectView<usize>| {
        let m = app.model();
        let at = v.selected_id().unwrap_or(0).min(m.checks.len().saturating_sub(1));
        v.clear();
        v.add_all(m.checks.iter().enumerate().map(|(i, c)| (check_row(c, i == at), i)));
        v.set_selection(at);
    });
}

fn log_destination(app: &App) {
    let m = app.model();
    if let Some(card) = &m.card {
        let text = format!("Using the {} {}: {}", card.place(), tilde(&card.root), plural(m.scanned.len(), "plugin"));
        app.log(Level::Info, &text);
        match m.updates().len() {
            0 => {}
            n => app.log(
                Level::Warn,
                &format!("{} available. Press c to see them, or a to update all", plural(n, "update")),
            ),
        }
    }
}

/// The entry the keys act on: the highlighted row of the page on screen.
fn target(siv: &mut Cursive) -> Option<usize> {
    let app = App::get(siv);
    let page = siv.call_on_name("pages", |p: &mut TabView| p.active()).flatten();
    if page == Some(1) {
        let row = siv.call_on_name("checks", |v: &mut SelectView<usize>| v.selected_id()).flatten()?;
        return app.model().checks.get(row)?.entry;
    }
    app.model().current()
}

fn open_url(url: &str) {
    let program = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let quiet = std::process::Stdio::null;
    let child = std::process::Command::new(program).arg(url).stdout(quiet()).stderr(quiet()).spawn();
    if let Ok(mut child) = child {
        thread::spawn(move || child.wait());
    }
}

fn open_selected(siv: &mut Cursive) {
    if let Some(i) = target(siv) {
        let url = App::get(siv).model().all[i].page();
        open_url(&url);
    }
}

fn install_selected(siv: &mut Cursive) {
    if let Some(i) = target(siv) {
        start(siv, vec![i]);
    }
}

fn update_all(siv: &mut Cursive) {
    let app = App::get(siv);
    let list = app.model().updates();
    if list.is_empty() {
        app.log(Level::Info, "Nothing to update");
    } else {
        start(siv, list);
    }
}

fn message(siv: &mut Cursive, title: &str, text: &str) {
    siv.add_layer(
        Dialog::around(TextView::new(text).max_width(64))
            .title(title)
            .title_delimiters(false)
            .padding_lrtb(2, 2, 1, 1)
            .dismiss_button("OK")
            .dismiss_on(Key::Esc),
    );
}

fn remove_selected(siv: &mut Cursive) {
    let app = App::get(siv);
    let Some(i) = target(siv) else { return };
    let (name, id, record, place) = {
        let m = app.model();
        let Some(card) = &m.card else { return };
        (m.all[i].name.clone(), m.all[i].id.clone(), m.statuses[i].record.clone(), card.place())
    };
    let Some(record) = record else {
        app.log(Level::Info, &format!("{name} wasn't installed by this tool, so it can't remove it"));
        return;
    };
    if app.busy.load(Ordering::Acquire) {
        return;
    }
    let confirm = move |s: &mut Cursive| {
        s.pop_layer();
        let app = App::get(s);
        let result = app.model().card.as_mut().map(|c| c.uninstall(&id));
        match result {
            Some(Ok(folders)) => app.log(Level::Good, &format!("Removed {}", folders.join(", "))),
            Some(Err(err)) => message(s, "Could not remove it", &format!("{err:#}")),
            None => {}
        }
        rescan(s);
    };
    let yes = confirm.clone();
    let dialog = Dialog::around(TextView::new(format!("Delete from the {place}?\n\n{}", record.folders.join("\n"))))
        .title(format!("Remove {name}"))
        .title_delimiters(false)
        .padding_lrtb(2, 2, 1, 1)
        .button("Yes", confirm)
        .dismiss_button("No")
        .dismiss_on(Key::Esc)
        .dismiss_on('n');
    siv.add_layer(OnEventView::new(dialog).on_event('y', yes));
}

fn details_dialog(siv: &mut Cursive) {
    let app = App::get(siv);
    let (text, action, removable, website) = {
        let m = app.model();
        let Some(i) = m.current() else { return };
        let (fx, st) = (&m.all[i], &m.statuses[i]);
        let action = match st.state {
            State::Update => Some("Update"),
            State::Installed => Some("Reinstall"),
            _ if fx.downloadable() => Some("Download"),
            _ => None,
        };
        (describe(&m, i), action, st.record.is_some(), fx.page())
    };
    let mut dialog = Dialog::around(TextView::new(text).scrollable().fixed_width(76))
        .title("Details")
        .title_delimiters(false)
        .padding_lrtb(2, 2, 1, 0);
    if let Some(action) = action {
        dialog.add_button(action, |s| {
            s.pop_layer();
            install_selected_entry(s);
        });
    }
    if removable {
        dialog.add_button("Remove", |s| {
            s.pop_layer();
            remove_selected(s);
        });
    }
    let page = website.clone();
    dialog.add_button("Open page", move |_| open_url(&page));
    let mut dialog = dialog.dismiss_button("Close");
    dialog.set_focus(DialogFocus::Button(0));

    let step = |s: &mut Cursive, by: isize| {
        s.pop_layer();
        {
            let app = App::get(s);
            let mut m = app.model();
            m.selected = m.selected.saturating_add_signed(by).min(m.visible.len().saturating_sub(1));
        }
        details_dialog(s);
    };
    let mut view = OnEventView::new(dialog)
        .on_pre_event(Key::Up, move |s| step(s, -1))
        .on_pre_event(Key::Down, move |s| step(s, 1))
        .on_event('o', move |_| open_url(&website))
        .on_event(Key::Backspace, |s| {
            s.pop_layer();
        })
        .on_event(Key::Esc, |s| {
            s.pop_layer();
        });
    if action.is_some() {
        view = view.on_event('d', |s| {
            s.pop_layer();
            install_selected_entry(s);
        });
    }
    if removable {
        view = view.on_event('x', |s| {
            s.pop_layer();
            remove_selected(s);
        });
    }
    siv.add_layer(view);
}

/// Like `install_selected`, but always the entry the details show.
fn install_selected_entry(siv: &mut Cursive) {
    let entry = App::get(siv).model().current();
    if let Some(i) = entry {
        start(siv, vec![i]);
    }
}

fn choose_destination(siv: &mut Cursive) {
    let app = App::get(siv);
    if app.busy.load(Ordering::Acquire) || siv.find_name::<SelectView<(PathBuf, bool)>>("places").is_some() {
        return;
    }
    let cards = app.card_path.clone().map_or_else(find_cards, |p| vec![p]);
    let mut places = SelectView::<(PathBuf, bool)>::new();
    for path in &cards {
        places.add_item(format!("SD card       {}", tilde(path)), (path.clone(), true));
    }
    places.add_item(format!("Local folder  {}", tilde(&app.folder)), (app.folder.clone(), false));
    let current = app.model().card.as_ref().map(|c| c.root.clone());
    let at = places.iter().position(|(_, (path, _))| Some(path) == current.as_ref());
    places.set_selection(at.unwrap_or(0));
    places.set_on_submit(|s, (path, is_card): &(PathBuf, bool)| {
        let kind = if *is_card { Kind::Card } else { Kind::Folder };
        match Card::open(path, kind) {
            Ok(card) => {
                s.pop_layer();
                let app = App::get(s);
                app.model().card = Some(card);
                rescan(s);
                log_destination(&app);
            }
            Err(err) => message(s, "Could not use that", &format!("{err:#}")),
        }
    });
    let hint = if cards.is_empty() {
        "No SD card found. Insert it, then press t to look again."
    } else {
        "↑↓ to move, Enter to choose, Esc to cancel."
    };
    siv.add_layer(
        Dialog::around(
            LinearLayout::vertical()
                .child(places.with_name("places"))
                .child(DummyView)
                .child(TextView::new(StyledString::styled(hint, dim()))),
        )
        .title("Install Knob FX to")
        .title_delimiters(false)
        .padding_lrtb(2, 2, 1, 1)
        .dismiss_on(Key::Esc),
    );
}

fn about(siv: &mut Cursive) {
    message(
        siv,
        "About",
        "knobfx-cli downloads and updates Knob FX for the Akai MPC Sample.\n\n\
         Catalog data: Sample Mods (https://samplemods.com), CC BY 4.0.\n\
         Interface: Cursive (https://github.com/gyscos/cursive), MIT.\n\n\
         Each Knob FX belongs to its maker. Not affiliated with Akai Professional or inMusic Brands.",
    );
}

fn build_menubar(siv: &mut Cursive) {
    let mut sorts = menu::Tree::new();
    for sort in Sort::ALL {
        sorts.add_leaf(sort.label(), move |s| set_sort(s, sort));
    }
    let mut themes = menu::Tree::new();
    for (i, scheme) in SCHEMES.iter().enumerate() {
        themes.add_leaf(scheme.name, move |s| set_scheme(s, i));
    }
    siv.menubar()
        .add_subtree(
            "Knob FX",
            menu::Tree::new()
                .leaf("Download / update", install_selected)
                .leaf("Update all", update_all)
                .leaf("Remove…", remove_selected)
                .leaf("Open page", open_selected)
                .delimiter()
                .leaf("Destination…", choose_destination)
                .delimiter()
                .leaf("Quit", quit),
        )
        .add_subtree(
            "View",
            menu::Tree::new()
                .leaf("Catalog", |s| show_page(s, 0))
                .leaf("Installed", |s| show_page(s, 1))
                .leaf("Activity", |s| show_page(s, 2))
                .delimiter()
                .leaf("Installed only", toggle_installed),
        )
        .add_subtree("Sort", sorts.delimiter().leaf("Reverse", reverse))
        .add_subtree("Theme", themes)
        .add_leaf("About", about);
    siv.set_autohide_menu(false);
}

// ---------------------------------------------------------------------------
// Installing, in a background thread

type Sink = cursive::CbSink;

/// Show a dialog from the worker, and wait for its answer. `None` when it was dismissed: closing
/// the dialog drops the sender.
fn ask<T: Send + 'static>(sink: &Sink, show: impl FnOnce(&mut Cursive, mpsc::Sender<T>) + Send + 'static) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    sink.send(Box::new(move |s| show(s, tx))).ok()?;
    rx.recv().ok()
}

/// Tick boxes for the effects of a pack.
fn ask_picks(siv: &mut Cursive, title: String, packages: Vec<Package>, tx: mpsc::Sender<Vec<Package>>) {
    let mut boxes = LinearLayout::vertical();
    for (i, p) in packages.iter().enumerate() {
        boxes.add_child(Checkbox::labelled(format!(" {}", p.label)).checked().with_name(format!("pick{i}")));
    }
    let count = packages.len();
    let submit = move |s: &mut Cursive| {
        let picked: Vec<Package> = (0..count)
            .filter(|i| s.call_on_name(&format!("pick{i}"), |c: &mut Checkbox| c.is_checked()) == Some(true))
            .map(|i| packages[i].clone())
            .collect();
        if !picked.is_empty() {
            let _ = tx.send(picked);
            s.pop_layer();
        }
    };
    let toggle = move |s: &mut Cursive| {
        let names: Vec<String> = (0..count).map(|i| format!("pick{i}")).collect();
        let all = names.iter().all(|n| s.call_on_name(n, |c: &mut Checkbox| c.is_checked()) == Some(true));
        for name in &names {
            s.call_on_name(name, |c: &mut Checkbox| {
                c.set_checked(!all);
            });
        }
    };
    // Enter on a tick box installs; Space ticks.
    let boxes = OnEventView::new(boxes).on_pre_event(Key::Enter, submit.clone());
    let hint = "Space ticks, a ticks all or none, Enter installs.";
    let dialog = Dialog::around(
        LinearLayout::vertical()
            .child(boxes.scrollable())
            .child(DummyView)
            .child(TextView::new(StyledString::styled(hint, dim()))),
    )
    .title(title)
    .title_delimiters(false)
    .padding_lrtb(2, 2, 1, 1)
    .button("Install", submit)
    .dismiss_button("Cancel")
    .dismiss_on(Key::Esc);
    siv.add_layer(OnEventView::new(dialog).on_event('a', toggle));
}

fn ask_replace(siv: &mut Cursive, folder: &str, place: &str, tx: mpsc::Sender<bool>) {
    let answer = move |yes: bool| {
        let tx = tx.clone();
        move |s: &mut Cursive| {
            let _ = tx.send(yes);
            s.pop_layer();
        }
    };
    let text = format!("This folder is already {place}, and knobfx-cli didn't install it:\n\n{folder}\n\nReplace it?");
    let dialog = Dialog::around(TextView::new(text).max_width(64))
        .title("Replace it?")
        .title_delimiters(false)
        .padding_lrtb(2, 2, 1, 1)
        .button("Replace", answer(true))
        .button("Keep", answer(false));
    siv.add_layer(
        OnEventView::new(dialog)
            .on_event('y', answer(true))
            .on_event('n', answer(false))
            .on_event(Key::Esc, answer(false)),
    );
}

const PROGRESS: &str = "progress";

/// Install or update entries one after another.
fn start(siv: &mut Cursive, entries: Vec<usize>) {
    let app = App::get(siv);
    if app.model().card.is_none() {
        choose_destination(siv);
        return;
    }
    if let [i] = entries[..] {
        let m = app.model();
        let fx = &m.all[i];
        if !fx.downloadable() {
            let place = fx.website.clone().unwrap_or_else(|| fx.page());
            let (title, page) = (fx.name.clone(), fx.page());
            drop(m);
            siv.add_layer(
                Dialog::around(
                    TextView::new(format!("This one can't be downloaded here. Get it from:\n\n{place}")).max_width(64),
                )
                .title(title)
                .title_delimiters(false)
                .padding_lrtb(2, 2, 1, 1)
                .button("Open page", move |s| {
                    s.pop_layer();
                    open_url(&page);
                })
                .dismiss_button("Close")
                .dismiss_on(Key::Esc),
            );
            return;
        }
    }
    if app.busy.swap(true, Ordering::AcqRel) {
        return;
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let bar = Counter::new(0);
    let stop = {
        let cancel = cancel.clone();
        move |s: &mut Cursive| {
            cancel.store(true, Ordering::Relaxed);
            s.call_on_name("stage", |t: &mut TextView| t.set_content("Cancelling…"));
        }
    };
    let dialog = Dialog::around(
        LinearLayout::vertical()
            .child(TextView::new("Checking the latest release…").no_wrap().with_name("stage"))
            .child(DummyView)
            .child(
                ProgressBar::new()
                    .style(BarStyle::Block)
                    .track(&theme::DIM)
                    .range(0, 1000)
                    .with_value(bar.clone())
                    .fixed_width(56),
            ),
    )
    .title("Installing")
    .title_delimiters(false)
    .padding_lrtb(2, 2, 1, 1)
    .button("Cancel", stop.clone())
    .with_name(PROGRESS);
    siv.add_layer(OnEventView::new(dialog).on_event(Key::Esc, stop));

    let sink = siv.cb_sink().clone();
    thread::spawn(move || {
        let total = entries.len();
        let mut errors = Vec::new();
        for (n, i) in VecDeque::from(entries).into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let (fx, st) = {
                let m = app.model();
                (m.all[i].clone(), m.statuses[i].clone())
            };
            let count = if total > 1 { format!(" ({}/{total})", n + 1) } else { String::new() };
            let title = format!("{}{count}", fx.name);
            let _ = sink.send(Box::new(move |s| {
                s.call_on_name(PROGRESS, |d: &mut Dialog| d.set_title(title));
            }));
            bar.set(0);
            match install_one(&app, &sink, &bar, &cancel, &fx, &st) {
                Ok(true) => {
                    let place = app.model().card.as_ref().map_or("in the destination", Card::at);
                    let version = fx.version().map(|v| format!(" {v}")).unwrap_or_default();
                    app.log(Level::Good, &format!("{}{version} is {place}", fx.name));
                }
                Ok(false) => app.log(Level::Info, &format!("{}: nothing copied", fx.name)),
                Err(_) if cancel.load(Ordering::Relaxed) => app.log(Level::Info, &format!("{}: cancelled", fx.name)),
                Err(err) => {
                    app.log(Level::Error, &format!("{}: {err:#}", fx.name));
                    errors.push(format!("{}: {err:#}", fx.name));
                }
            }
        }
        app.busy.store(false, Ordering::Release);
        let _ = sink.send(Box::new(move |s| {
            let screen = s.screen_mut();
            if let Some(at) = screen.find_layer_from_name(PROGRESS) {
                screen.remove_layer(at);
            }
            rescan(s);
            if !errors.is_empty() {
                message(s, "Something went wrong", &errors.join("\n\n"));
            }
        }));
    });
}

fn install_one(app: &App, sink: &Sink, bar: &Counter, cancel: &AtomicBool, fx: &Fx, st: &Status) -> Result<bool> {
    let stage = |text: &str| {
        let text = text.to_owned();
        let _ = sink.send(Box::new(move |s| {
            s.call_on_name("stage", |t: &mut TextView| t.set_content(text));
        }));
    };
    stage("Checking the latest release…");
    let mut packages = install::resolve(fx)?;
    if matches!(st.state, State::Update | State::Installed) {
        packages = install::same_picks(packages, &st.picks());
    } else if packages.len() > 1 {
        let title = format!("{}: which effects?", fx.name);
        match ask(sink, move |s, tx| ask_picks(s, title, packages, tx)) {
            Some(picked) => packages = picked,
            None => return Ok(false),
        }
    }
    let staged = install::stage(
        packages,
        &|text| {
            bar.set(0);
            stage(text);
            app.log(Level::Info, text);
        },
        &|done, total| {
            bar.set((done * 1000).checked_div(total).unwrap_or(0) as usize);
        },
        cancel,
    )?;
    let Some(mut card) = app.model().card.clone() else { return Ok(false) };
    let mut keep = HashSet::new();
    for folder in staged.conflicts(fx, &card) {
        let (name, place) = (folder.clone(), card.at());
        if !app.yes && ask(sink, move |s, tx| ask_replace(s, &name, place, tx)) != Some(true) {
            keep.insert(folder);
        }
    }
    anyhow::ensure!(!cancel.load(Ordering::Relaxed), "Cancelled");
    stage("Copying…");
    app.copying.store(true, Ordering::Release);
    let result = staged.commit(fx, &mut card, &keep, &|text| app.log(Level::Info, text));
    app.copying.store(false, Ordering::Release);
    let done = result?;
    app.model().card = Some(card);
    Ok(!done.is_empty())
}
