//! The floating capsule. It is a Wayland layer surface that never takes keyboard focus and
//! lets clicks pass through, so pasting always lands in the app the user was in.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use gtk4::prelude::*;
use gtk4::{self as gtk, cairo, gdk, gio, glib};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use crate::audio::Level;
use crate::pipeline::UiEvent;

const WIDTH: i32 = 240;
/// With live text, the capsule grows up to this width.
const MAX_WIDTH: i32 = 560;
/// It grows in steps, so it does not resize with every word.
const WIDTH_STEP: i32 = 48;
const HEIGHT: i32 = 40;
const BOTTOM_MARGIN: i32 = 64;
const BARS: usize = 22;
const BAR_WIDTH: f64 = 3.0;
const BAR_GAP: f64 = 3.0;
/// Next to live text, the waveform keeps the newest bars at the left.
const COMPACT_BARS: usize = 14;
const COMPACT_LEFT: f64 = 16.0;
const TEXT_LEFT: i32 = 108;
const TEXT_RIGHT: i32 = 58;
const TIMER_RIGHT: i32 = 16;
/// The waveform scrolls at a fixed rate whatever the monitor refresh rate is.
const SAMPLE_EVERY_US: i64 = 33_000;
const NOTICE_TIME: Duration = Duration::from_millis(2600);

const SURFACE_ALPHA: f64 = 0.96;

type Rgb = (f64, f64, f64);

/// Capsule colors: Pickforge v3 ("Marble and Ember") Presence + Plinth tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Theme {
    /// Floating pill surface (`surface-2` #17171A, no bordered chrome).
    surface: Rgb,
    /// Bars for dictation with AI cleanup (`ember` #FF7A1A).
    accent: Rgb,
    /// Bars for raw dictation (`marble` #E9E6DF).
    marble: Rgb,
    /// Notices and live text (`ink` #F2F2F3).
    text: Rgb,
    /// Quiet Plinth timer (`muted` #8B8B93).
    muted: Rgb,
}

impl Default for Theme {
    fn default() -> Self {
        Self {
            surface: (23.0 / 255.0, 23.0 / 255.0, 26.0 / 255.0),
            accent: (1.0, 122.0 / 255.0, 26.0 / 255.0),
            marble: (233.0 / 255.0, 230.0 / 255.0, 223.0 / 255.0),
            text: (242.0 / 255.0, 242.0 / 255.0, 243.0 / 255.0),
            muted: (139.0 / 255.0, 139.0 / 255.0, 147.0 / 255.0),
        }
    }
}

impl Theme {
    fn css(&self) -> String {
        let (r, g, b) = self.text;
        let (mr, mg, mb) = self.muted;
        format!(
            "window.pickscribe {{ background: transparent; }}\n\
             label.notice, label.live {{ color: rgb({r}, {g}, {b}); font-family: 'Geist', 'Inter', sans-serif; font-size: 12px; }}\n\
             label.live {{ font-size: 13px; }}\n\
             label.timer {{ color: rgb({mr}, {mg}, {mb}); font-family: 'Geist Mono', 'JetBrains Mono', monospace; font-size: 11px; font-variant-numeric: tabular-nums; }}",
            r = (r * 255.0).round(),
            g = (g * 255.0).round(),
            b = (b * 255.0).round(),
            mr = (mr * 255.0).round(),
            mg = (mg * 255.0).round(),
            mb = (mb * 255.0).round()
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Mode {
    Hidden,
    Listening { raw: bool },
    Thinking { raw: bool },
    Notice,
}

struct View {
    mode: Mode,
    theme: Theme,
    levels: VecDeque<f32>,
    now_us: i64,
    started_us: i64,
    last_second: i64,
    last_sample_us: i64,
    last_draw_us: i64,
    notice_id: u64,
    /// Live text while recording; empty shows the capsule as it looks without it.
    text: String,
    width: i32,
}

impl Default for View {
    fn default() -> Self {
        Self {
            mode: Mode::Hidden,
            theme: Theme::default(),
            levels: VecDeque::from(vec![0.0; BARS]),
            now_us: 0,
            started_us: 0,
            last_second: -1,
            last_sample_us: 0,
            last_draw_us: 0,
            notice_id: 0,
            text: String::new(),
            width: WIDTH,
        }
    }
}

#[derive(Clone)]
struct Widgets {
    window: gtk::ApplicationWindow,
    area: gtk::DrawingArea,
    label: gtk::Label,
    live: gtk::Label,
    timer: gtk::Label,
    view: Rc<RefCell<View>>,
    level: Level,
    tick: Rc<RefCell<Option<gtk::TickCallbackId>>>,
}

pub fn check_supported() -> anyhow::Result<()> {
    gtk::init()?;
    if !gtk4_layer_shell::is_supported() {
        anyhow::bail!(
            "PickScribe needs a Wayland compositor with wlr-layer-shell support (Hyprland, wlroots, or KDE)"
        );
    }
    Ok(())
}

pub fn run(events: async_channel::Receiver<UiEvent>, level: Level) {
    let app = gtk::Application::builder()
        .application_id("dev.pickforge.PickScribe")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(move |app| {
        // The capsule is hidden most of the time; keep the app alive without a visible window.
        std::mem::forget(app.hold());
        build(app, events.clone(), level.clone());
    });
    app.run_with_args::<&str>(&[]);
}

fn build(app: &gtk::Application, events: async_channel::Receiver<UiEvent>, level: Level) {
    install_css();
    let window = gtk::ApplicationWindow::new(app);
    window.add_css_class("pickscribe");
    window.set_default_size(WIDTH, HEIGHT);
    window.set_resizable(false);
    window.init_layer_shell();
    window.set_layer(Layer::Overlay);
    window.set_namespace(Some("pickscribe"));
    window.set_anchor(Edge::Bottom, true);
    window.set_margin(Edge::Bottom, BOTTOM_MARGIN);
    window.set_keyboard_mode(KeyboardMode::None);
    window.connect_realize(|window| {
        if let Some(surface) = window.surface() {
            surface.set_input_region(Some(&cairo::Region::create()));
        }
    });

    let view = Rc::new(RefCell::new(View::default()));
    let area = gtk::DrawingArea::builder()
        .content_width(WIDTH)
        .content_height(HEIGHT)
        .build();
    let draw_view = Rc::clone(&view);
    area.set_draw_func(move |_, cr, width, height| {
        draw(cr, f64::from(width), f64::from(height), &draw_view.borrow())
    });

    let label = gtk::Label::builder()
        .halign(gtk::Align::Center)
        .valign(gtk::Align::Center)
        .visible(false)
        .build();
    label.add_css_class("notice");
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_max_width_chars(30);
    let live = gtk::Label::builder()
        .halign(gtk::Align::Fill)
        .valign(gtk::Align::Center)
        .margin_start(TEXT_LEFT)
        .margin_end(TEXT_RIGHT)
        .xalign(0.0)
        .single_line_mode(true)
        .visible(false)
        .build();
    live.add_css_class("live");
    // The newest words matter most, so a long text loses its start.
    live.set_ellipsize(gtk::pango::EllipsizeMode::Start);
    // The waveform is drawn at the left in every locale, so the text keeps its side.
    live.set_direction(gtk::TextDirection::Ltr);
    let timer = make_timer_label();
    let overlay = gtk::Overlay::new();
    overlay.set_child(Some(&area));
    overlay.add_overlay(&label);
    overlay.add_overlay(&live);
    overlay.add_overlay(&timer);
    window.set_child(Some(&overlay));

    let widgets = Widgets {
        window,
        area,
        label,
        live,
        timer,
        view,
        level,
        tick: Rc::new(RefCell::new(None)),
    };
    glib::spawn_future_local(async move {
        while let Ok(event) = events.recv().await {
            apply(&widgets, event);
        }
    });
}

fn make_timer_label() -> gtk::Label {
    let timer = gtk::Label::builder()
        .halign(gtk::Align::End)
        .valign(gtk::Align::Center)
        .margin_end(TIMER_RIGHT)
        .single_line_mode(true)
        .visible(false)
        .build();
    timer.add_css_class("timer");
    timer
}

fn format_elapsed(seconds: u64) -> String {
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

fn install_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(&Theme::default().css());
    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

/// Updates animation state and returns whether a redraw is due (capped to ~30 fps).
fn tick(view: &mut View, now_us: i64, level: &Level) -> bool {
    view.now_us = now_us;
    match view.mode {
        Mode::Listening { .. } => {
            if view.last_sample_us != 0 && now_us - view.last_sample_us < SAMPLE_EVERY_US {
                return false;
            }
            view.last_sample_us = now_us;
            view.last_draw_us = now_us;
            view.levels.pop_front();
            view.levels
                .push_back(bar_height(f32::from_bits(level.load(Ordering::Relaxed))));
            true
        }
        Mode::Thinking { .. } => {
            if view.last_draw_us != 0 && now_us - view.last_draw_us < SAMPLE_EVERY_US {
                return false;
            }
            view.last_draw_us = now_us;
            true
        }
        Mode::Hidden | Mode::Notice => false,
    }
}

/// Attaches the GTK frame-clock tick only while the capsule animates, so idle and static
/// notice states cause zero wakeups.
fn sync_tick(widgets: &Widgets, animate: bool) {
    if !animate {
        if let Some(id) = widgets.tick.borrow_mut().take() {
            id.remove();
        }
        return;
    }
    if widgets.tick.borrow().is_some() {
        return;
    }
    let view = Rc::clone(&widgets.view);
    let level = widgets.level.clone();
    let timer = widgets.timer.clone();
    let slot = Rc::clone(&widgets.tick);
    let id = widgets.area.add_tick_callback(move |area, clock| {
        let mut view = view.borrow_mut();
        if matches!(view.mode, Mode::Hidden | Mode::Notice) {
            *slot.borrow_mut() = None;
            return glib::ControlFlow::Break;
        }
        let now_us = clock.frame_time();
        if matches!(view.mode, Mode::Listening { .. }) {
            if view.started_us == 0 {
                view.started_us = now_us;
            }
            let elapsed = (now_us - view.started_us).max(0) / 1_000_000;
            if elapsed != view.last_second {
                view.last_second = elapsed;
                timer.set_text(&format_elapsed(elapsed as u64));
            }
        }
        if tick(&mut view, now_us, &level) {
            area.queue_draw();
        }
        glib::ControlFlow::Continue
    });
    *widgets.tick.borrow_mut() = Some(id);
}

/// Maps microphone RMS to 0..1. The curve lifts quiet speech so the bars react to it.
fn bar_height(rms: f32) -> f32 {
    (rms * 14.0).clamp(0.0, 1.0).powf(0.6)
}

fn apply(widgets: &Widgets, event: UiEvent) {
    if let UiEvent::Live(text) = event {
        show_text(widgets, text);
        return;
    }
    // Release the borrow before touching widgets, which may draw synchronously.
    let notice = {
        let mut view = widgets.view.borrow_mut();
        match &event {
            UiEvent::Listening { raw } => {
                view.mode = Mode::Listening { raw: *raw };
                view.levels.iter_mut().for_each(|level| *level = 0.0);
                view.started_us = 0;
                view.last_second = -1;
                view.last_sample_us = 0;
                view.last_draw_us = 0;
                view.text.clear();
            }
            // The text heard so far stays while the rest is processed.
            UiEvent::Thinking { raw } => {
                view.mode = Mode::Thinking { raw: *raw };
                view.last_draw_us = 0;
            }
            UiEvent::Hidden => view.mode = Mode::Hidden,
            UiEvent::Notice(_) => {
                view.mode = Mode::Notice;
                view.notice_id += 1;
                view.text.clear();
            }
            UiEvent::Live(_) => {}
        }
        view.notice_id
    };
    match event {
        UiEvent::Hidden => {
            sync_tick(widgets, false);
            widgets.timer.set_visible(false);
            widgets.window.set_visible(false);
            // A hidden capsule holds no text.
            clear_text(widgets);
        }
        UiEvent::Notice(text) => {
            sync_tick(widgets, false);
            clear_text(widgets);
            widgets.timer.set_visible(false);
            widgets.label.set_text(&text);
            widgets.label.set_visible(true);
            widgets.window.set_visible(true);
            widgets.area.queue_draw();
            hide_notice_later(widgets.clone(), notice);
        }
        UiEvent::Listening { .. } => {
            clear_text(widgets);
            widgets.label.set_visible(false);
            widgets.timer.set_text("00:00");
            widgets.timer.set_visible(true);
            widgets.window.set_visible(true);
            widgets.area.queue_draw();
            sync_tick(widgets, true);
        }
        UiEvent::Thinking { .. } => {
            widgets.label.set_visible(false);
            widgets.timer.set_visible(false);
            widgets.window.set_visible(true);
            widgets.area.queue_draw();
            sync_tick(widgets, true);
        }
        UiEvent::Live(_) => {}
    }
}

/// Shows live text while listening, widening the capsule to fit it.
fn show_text(widgets: &Widgets, text: String) {
    if !matches!(widgets.view.borrow().mode, Mode::Listening { .. }) {
        return;
    }
    // The text went away, as when a preview turned out to be a noise.
    if text.is_empty() {
        if !widgets.view.borrow().text.is_empty() {
            clear_text(widgets);
        }
        return;
    }
    let width = {
        let mut view = widgets.view.borrow_mut();
        let (text_width, _) = widgets.live.create_pango_layout(Some(&text)).pixel_size();
        // Never narrower within a recording, so a revised tail does not make it jump.
        view.width = view.width.max(capsule_width(text_width));
        view.text = text;
        view.width
    };
    widgets.live.set_text(&widgets.view.borrow().text);
    widgets.live.set_visible(true);
    resize(widgets, width);
}

fn clear_text(widgets: &Widgets) {
    widgets.view.borrow_mut().text.clear();
    widgets.view.borrow_mut().width = WIDTH;
    widgets.live.set_visible(false);
    widgets.live.set_text("");
    resize(widgets, WIDTH);
}

fn resize(widgets: &Widgets, width: i32) {
    if widgets.area.content_width() != width {
        widgets.area.set_content_width(width);
        widgets.window.set_default_size(width, HEIGHT);
    }
}

/// The capsule width for text this wide, rounded up to a step.
fn capsule_width(text_width: i32) -> i32 {
    let wanted = TEXT_LEFT + text_width.max(0) + TEXT_RIGHT;
    let stepped = (wanted + WIDTH_STEP - 1) / WIDTH_STEP * WIDTH_STEP;
    stepped.clamp(WIDTH, MAX_WIDTH)
}

fn hide_notice_later(widgets: Widgets, notice: u64) {
    glib::timeout_add_local_once(NOTICE_TIME, move || {
        let current = {
            let view = widgets.view.borrow();
            view.mode == Mode::Notice && view.notice_id == notice
        };
        if current {
            widgets.view.borrow_mut().mode = Mode::Hidden;
            widgets.window.set_visible(false);
        }
    });
}

fn draw(cr: &cairo::Context, width: f64, height: f64, view: &View) {
    let theme = view.theme;
    capsule(cr, 0.0, 0.0, width, height);
    let (r, g, b) = theme.surface;
    cr.set_source_rgba(r, g, b, SURFACE_ALPHA);
    let _ = cr.fill();
    let color = |raw: bool| if raw { theme.marble } else { theme.accent };
    let (count, left) = if view.text.is_empty() && !matches!(view.mode, Mode::Listening { .. }) {
        (BARS, (width - bars_width(BARS)) / 2.0)
    } else {
        (COMPACT_BARS, COMPACT_LEFT)
    };
    match view.mode {
        Mode::Listening { raw } => {
            let newest = view.levels.iter().skip(BARS - count).copied();
            bars(cr, left, height, newest, color(raw));
        }
        Mode::Thinking { raw } => {
            bars(
                cr,
                left,
                height,
                thinking_wave(view.now_us, count),
                color(raw),
            );
        }
        Mode::Hidden | Mode::Notice => {}
    }
}

fn bars_width(count: usize) -> f64 {
    count as f64 * (BAR_WIDTH + BAR_GAP) - BAR_GAP
}

fn capsule(cr: &cairo::Context, x: f64, y: f64, width: f64, height: f64) {
    let radius = height / 2.0;
    cr.new_sub_path();
    cr.arc(
        x + width - radius,
        y + radius,
        radius,
        -std::f64::consts::FRAC_PI_2,
        std::f64::consts::FRAC_PI_2,
    );
    cr.arc(
        x + radius,
        y + radius,
        radius,
        std::f64::consts::FRAC_PI_2,
        3.0 * std::f64::consts::FRAC_PI_2,
    );
    cr.close_path();
}

/// Accent bars mean the text will go through AI cleanup; text-colored bars mean raw text.
fn bars(
    cr: &cairo::Context,
    left: f64,
    height: f64,
    levels: impl Iterator<Item = f32>,
    (r, g, b): Rgb,
) {
    cr.set_source_rgb(r, g, b);
    cr.set_line_width(BAR_WIDTH);
    cr.set_line_cap(cairo::LineCap::Round);
    let left = left + BAR_WIDTH / 2.0;
    let span = height - 18.0;
    for (index, level) in levels.enumerate() {
        let x = left + index as f64 * (BAR_WIDTH + BAR_GAP);
        let half = (f64::from(level) * span).max(1.0) / 2.0;
        cr.move_to(x, height / 2.0 - half);
        cr.line_to(x, height / 2.0 + half);
    }
    let _ = cr.stroke();
}

/// A pulse that sweeps across the bars while Whisper and the cleanup run.
fn thinking_wave(now_us: i64, count: usize) -> impl Iterator<Item = f32> {
    let seconds = now_us as f64 / 1_000_000.0;
    let center = (count as f64 - 1.0) * (0.5 - 0.5 * (seconds * 2.4).cos());
    (0..count).map(move |index| {
        let distance = index as f64 - center;
        (0.12 + 0.55 * (-(distance * distance) / 8.0).exp()) as f32
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bar_height_is_bounded_and_rises_with_level() {
        assert_eq!(bar_height(0.0), 0.0);
        assert!(bar_height(0.01) < bar_height(0.05));
        assert_eq!(bar_height(5.0), 1.0);
    }

    #[test]
    fn capsule_grows_in_steps_up_to_the_maximum() {
        assert_eq!(capsule_width(0), WIDTH);
        assert_eq!(capsule_width(60), WIDTH);
        assert_eq!(capsule_width(200) % WIDTH_STEP, 0);
        assert!(capsule_width(200) >= TEXT_LEFT + 200 + TEXT_RIGHT);
        assert_eq!(capsule_width(200), capsule_width(205));
        assert_eq!(capsule_width(5_000), MAX_WIDTH);
        // The compact waveform ends before the text starts.
        assert!(COMPACT_LEFT + bars_width(COMPACT_BARS) < f64::from(TEXT_LEFT));
    }

    #[test]
    fn elapsed_timer_formats_minutes_and_seconds() {
        assert_eq!(format_elapsed(0), "00:00");
        assert_eq!(format_elapsed(7), "00:07");
        assert_eq!(format_elapsed(65), "01:05");
    }

    #[test]
    fn thinking_wave_stays_in_range() {
        for now in [0, 400_000, 1_300_000, 9_999_999] {
            let wave: Vec<f32> = thinking_wave(now, BARS).collect();
            assert_eq!(wave.len(), BARS);
            assert!(wave.iter().all(|level| (0.1..=0.7).contains(level)));
        }
    }

    #[test]
    fn tick_throttles_redraws_to_30fps_and_stays_silent_when_static() {
        let level = Level::default();
        let mut view = View::default();
        assert!(!tick(&mut view, 100_000, &level));
        view.mode = Mode::Notice;
        assert!(!tick(&mut view, 200_000, &level));
        view.mode = Mode::Listening { raw: false };
        assert!(tick(&mut view, 100_000, &level));
        assert!(!tick(&mut view, 110_000, &level));
        assert!(tick(&mut view, 133_000, &level));
        view.mode = Mode::Thinking { raw: false };
        view.last_draw_us = 0;
        assert!(tick(&mut view, 200_000, &level));
        assert!(!tick(&mut view, 210_000, &level));
        assert!(tick(&mut view, 233_000, &level));
    }
}
