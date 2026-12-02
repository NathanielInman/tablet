//! The drawer: an agent's request when one waits, then four tabs. Now has
//! each profile's state, its traffic and the buttons that fit it; Checks
//! has the probes, the tunnel's DNS and openvpn3's counters; Doctor has
//! openvpn3's health; History has what happened.

use crate::anim::{Motion, Spring};
use crate::stage::Stage;
use bar_anchor::Anchor;
use bar_anchor::outside::Outside;
use gtk::prelude::*;
use gtk::{gdk, glib};
use gtk4_layer_shell::{Edge as LsEdge, Layer, LayerShell};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::{Duration, Instant};
use tablet_core::config::Config;
use tablet_core::model::{Phase, ProfileView, Snapshot};
use tablet_core::protocol::{Event, Request};
use tablet_core::text::{ago, bytes, rate, span, when};
use tablet_core::view::{self, Act};

pub enum Msg {
    /// Another app's drawer opened: close this one.
    OtherDrawerOpened,
    Event(Event),
    /// The daemon's stream ended: what is shown is the last there was.
    Lost,
    /// A watched stylesheet or the config changed.
    Restyle,
    /// A command the user gave failed.
    Error(String),
    /// A command said what it did.
    Said(String),
}

const DOT: &str = "\u{25cf}";
const OK: &str = "\u{2713}";
const BAD: &str = "\u{2717}";
/// Seconds of traffic the graph keeps.
const GRAPH_SECS: usize = 60;
/// How long a command's message stays in the notice line, and an error.
const NOTICE_FOR: Duration = Duration::from_secs(4);
const ERROR_FOR: Duration = Duration::from_secs(15);
/// The daemon sends a snapshot every few seconds whatever happens; this long
/// without one, it hangs.
const QUIET_FOR: f64 = 20.0;
/// How long a second press has to follow the first.
const AGAIN_FOR: f64 = 4.0;
/// How long a button (or what Enter does) has to have been there before a
/// press counts as meant for it.
const SETTLES: Duration = Duration::from_millis(400);
/// How tall a request's command or reason may be before it scrolls, so its
/// buttons stay in reach however long it is.
const ASK_TEXT_MAX: i32 = 96;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Now,
    Checks,
    Doctor,
    History,
}

impl Tab {
    const ALL: [Tab; 4] = [Tab::Now, Tab::Checks, Tab::Doctor, Tab::History];

    /// As `tablet toggle --tab` spells it.
    fn named(name: &str) -> Option<Tab> {
        match name {
            "now" => Some(Tab::Now),
            "checks" => Some(Tab::Checks),
            "doctor" => Some(Tab::Doctor),
            "history" => Some(Tab::History),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Tab::Now => "Now",
            Tab::Checks => "Checks",
            Tab::Doctor => "Doctor",
            Tab::History => "History",
        }
    }
}

/// A line of text. It ellipsizes rather than widen the panel, but for the
/// small capitals, which are short and whose letter spacing GTK leaves out
/// when it measures an ellipsized line.
fn label(text: &str, classes: &[&str]) -> gtk::Label {
    let l = gtk::Label::new(Some(text));
    l.set_xalign(0.0);
    if !classes.contains(&"t-label") {
        l.set_ellipsize(gtk::pango::EllipsizeMode::End);
    }
    for c in classes {
        l.add_css_class(c);
    }
    l
}

fn wrapped(text: &str, classes: &[&str]) -> gtk::Label {
    let l = label(text, classes);
    l.set_ellipsize(gtk::pango::EllipsizeMode::None);
    l.set_wrap(true);
    l.set_wrap_mode(gtk::pango::WrapMode::WordChar);
    l
}

/// Wrapped text that scrolls when there is too much of it.
fn bounded(text: &str, classes: &[&str]) -> gtk::ScrolledWindow {
    let l = wrapped(text, classes);
    l.set_selectable(false);
    let sw = gtk::ScrolledWindow::new();
    sw.set_hscrollbar_policy(gtk::PolicyType::Never);
    sw.set_propagate_natural_height(true);
    sw.set_max_content_height(ASK_TEXT_MAX);
    sw.set_child(Some(&l));
    sw
}

/// The widget of that name under `root`.
fn named(root: &impl IsA<gtk::Widget>, name: &str) -> Option<gtk::Widget> {
    let mut child = root.as_ref().first_child();
    while let Some(c) = child {
        if c.widget_name() == name {
            return Some(c);
        }
        if let Some(found) = named(&c, name) {
            return Some(found);
        }
        child = c.next_sibling();
    }
    None
}

fn clear(b: &gtk::Box) {
    while let Some(c) = b.first_child() {
        b.remove(&c);
    }
}

fn card(classes: &[&str]) -> gtk::Box {
    let b = gtk::Box::new(gtk::Orientation::Vertical, 6);
    b.add_css_class("card");
    for c in classes {
        b.add_css_class(c);
    }
    b
}

/// A row of a small uppercase label and something on the right.
fn heading(left: &str, right: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    row.add_css_class("heading");
    let l = label(left, &["t-label"]);
    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
    l.set_hexpand(true);
    row.append(&l);
    if !right.is_empty() {
        row.append(&label(right, &["t-label"]));
    }
    row
}

/// A check line: a mark, the text, and a value on the right.
fn mark_row(ok: Option<bool>, text: &str, right: &str) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let (glyph, class) = match ok {
        Some(true) => (OK, "ok"),
        Some(false) => (BAD, "bad"),
        None => (DOT, "dim"),
    };
    let m = label(glyph, &["mark", class]);
    m.set_ellipsize(gtk::pango::EllipsizeMode::None);
    m.set_valign(gtk::Align::Start);
    m.update_property(&[gtk::accessible::Property::Label(match ok {
        Some(true) => "ok",
        Some(false) => "failed",
        None => "note",
    })]);
    row.append(&m);
    let t = label(text, &[]);
    t.set_hexpand(true);
    t.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    t.set_tooltip_text(Some(text));
    row.append(&t);
    if !right.is_empty() {
        let r = label(right, &["dim", "num"]);
        r.set_xalign(1.0);
        row.append(&r);
    }
    row
}

/// A probe: its whole target on one line, what is wrong with it under that.
fn probe_row(p: &tablet_core::checks::Probe, device: &str) -> gtk::Box {
    let around = p.bypasses(device);
    let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let ms = if p.ok {
        format!("{} ms", p.ms)
    } else {
        String::new()
    };
    b.append(&mark_row(
        if around { None } else { Some(p.ok) },
        &p.target,
        &ms,
    ));
    let why = if around {
        Some(format!(
            "answered through {}, not {device}",
            p.via.as_deref().unwrap_or("another interface")
        ))
    } else if p.ok {
        None
    } else {
        Some(p.error.clone().unwrap_or_else(|| "no answer".into()))
    };
    if let Some(w) = why {
        let l = wrapped(&w, &["reason", if around { "wait" } else { "bad" }]);
        l.set_margin_start(20);
        b.append(&l);
    }
    b
}

fn phase_class(p: Phase) -> &'static str {
    match p {
        Phase::Held => "held",
        Phase::Off => "off",
        Phase::Starting | Phase::Reconnecting | Phase::SignIn => "wait",
        Phase::Stale => "stale",
        Phase::Failed | Phase::Dropped => "bad",
    }
}

fn lamp_class(lamp: &str) -> &'static str {
    match lamp {
        "held" => "held",
        "unchecked" => "plain",
        "degraded" | "connecting" | "signin" | "asking" => "wait",
        "stale" => "stale",
        "failed" | "dropped" | "broken" => "bad",
        _ => "off",
    }
}

fn set_state(w: &impl IsA<gtk::Widget>, class: &str) {
    for c in ["held", "plain", "off", "wait", "stale", "bad"] {
        w.remove_css_class(c);
    }
    w.add_css_class(class);
}

fn find_monitor(name: &str) -> Option<gdk::Monitor> {
    let display = gdk::Display::default()?;
    let list = display.monitors();
    (0..list.n_items())
        .filter_map(|i| list.item(i).and_downcast::<gdk::Monitor>())
        .find(|m| m.connector().is_some_and(|c| c == name))
}

/// Sends a request the drawer does not need an answer to.
fn send_quiet(req: Request) {
    std::thread::spawn(move || {
        let _ = tablet_core::protocol::request(&req);
    });
}

/// Sends a command the user gave and reports what it did, or why it could
/// not, in the notice line.
fn send_with(tx: &async_channel::Sender<Msg>, req: Request) {
    let tx = tx.clone();
    std::thread::spawn(move || {
        let msg = match tablet_core::protocol::request(&req) {
            Ok(r) => match r.error {
                Some(e) => Msg::Error(e),
                None => match r.message {
                    Some(m) => Msg::Said(m),
                    None => return,
                },
            },
            Err(e) => Msg::Error(format!("{e:#}")),
        };
        let _ = tx.send_blocking(msg);
    });
}

/// Bytes in and out of a network device, from sysfs.
fn device_bytes(dev: &str) -> Option<(u64, u64)> {
    if dev.is_empty() || dev.contains('/') {
        return None;
    }
    let read = |what: &str| {
        std::fs::read_to_string(format!("/sys/class/net/{dev}/statistics/{what}"))
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
    };
    Some((read("rx_bytes")?, read("tx_bytes")?))
}

/// A device's traffic, a second at a time, for the graph.
#[derive(Default)]
struct Traffic {
    last: Option<(u64, u64)>,
    /// (in, out) bytes a second, oldest first.
    rates: VecDeque<(f64, f64)>,
    /// When the last sample was, in Unix seconds.
    at: f64,
}

impl Traffic {
    fn sample(&mut self, now: (u64, u64)) {
        if let Some((rx, tx)) = self.last {
            let r = (
                now.0.saturating_sub(rx) as f64,
                now.1.saturating_sub(tx) as f64,
            );
            self.rates.push_back(r);
            while self.rates.len() > GRAPH_SECS {
                self.rates.pop_front();
            }
        }
        self.last = Some(now);
        self.at = tablet_core::now();
    }

    /// The busiest second.
    fn peak(&self) -> f64 {
        self.rates
            .iter()
            .map(|(i, o)| i.max(*o))
            .fold(0.0, f64::max)
    }

    fn latest(&self) -> (f64, f64) {
        self.rates.back().copied().unwrap_or((0.0, 0.0))
    }
}

type Graphs = Rc<RefCell<HashMap<String, Traffic>>>;

/// A label whose text follows the clock (durations, "checked 40s ago").
struct Ticker {
    label: gtk::Label,
    text: Box<dyn Fn(f64) -> String>,
}

pub struct Drawer {
    window: gtk::ApplicationWindow,
    /// Closes the drawer on an outside press, which still lands. Only a
    /// layer surface has one.
    outside: Option<Rc<Outside>>,
    tx: async_channel::Sender<Msg>,
    stage: Stage,
    spring: Spring,
    visible: Cell<bool>,
    snap: RefCell<Option<Snapshot>>,
    cfg: RefCell<Config>,
    tab: Cell<Tab>,
    /// What the content was last built from, so it is rebuilt only when
    /// something shown changed.
    built: RefCell<String>,

    lamp: gtk::Label,
    sub: gtk::Label,
    chip: gtk::Label,
    notice: gtk::Label,
    foot: gtk::Label,
    /// Since when there is no daemon behind this.
    lost: Cell<Option<f64>>,
    /// When the last snapshot came.
    heard: Cell<f64>,
    /// You are moving with Tab, so Enter is the focused button's.
    tabbing: Cell<bool>,
    /// A rebuild took the focused button away: Enter is nobody's until you
    /// move again.
    unfocused: Cell<bool>,
    /// The profile whose reconnect was pressed once and takes a second press,
    /// and when.
    again: RefCell<Option<(String, f64)>>,
    /// Keys that are down: holding one is one press.
    down: RefCell<HashSet<gdk::Key>>,
    /// Since when each button (and what Enter does) has been there.
    since: RefCell<HashMap<String, Instant>>,
    /// The buttons there are.
    drawn: RefCell<HashSet<String>>,
    message: RefCell<Option<(String, bool)>>,
    message_timer: RefCell<Option<glib::SourceId>>,
    ask: gtk::Box,
    tabs: Vec<(Tab, gtk::Button)>,
    content: gtk::Box,
    tickers: RefCell<Vec<Ticker>>,
    graphs: Graphs,
    areas: RefCell<Vec<gtk::DrawingArea>>,
}

impl Drawer {
    pub fn new(app: &gtk::Application, tx: async_channel::Sender<Msg>, layer: bool) -> Rc<Drawer> {
        let (cfg, _) = Config::load();
        let window = gtk::ApplicationWindow::new(app);
        window.add_css_class("tablet");
        window.set_decorated(false);
        window.set_title(Some("Tablet"));
        if layer {
            window.init_layer_shell();
            window.set_layer(Layer::Overlay);
            window.set_namespace(Some("tablet"));
            for e in [LsEdge::Top, LsEdge::Bottom, LsEdge::Left, LsEdge::Right] {
                window.set_anchor(e, true);
            }
            window.set_exclusive_zone(0);
        }

        let lamp = label(DOT, &["lamp", "off"]);
        lamp.set_valign(gtk::Align::Center);
        let brand = label("TABLET", &["brand"]);
        let sub = label("", &["sub"]);
        sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let who = gtk::Box::new(gtk::Orientation::Vertical, 0);
        who.append(&brand);
        who.append(&sub);
        who.set_hexpand(true);
        let chip = label("off", &["chip", "off"]);
        chip.set_ellipsize(gtk::pango::EllipsizeMode::None);
        chip.set_valign(gtk::Align::Center);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        header.append(&lamp);
        header.append(&who);
        header.append(&chip);

        let notice = wrapped("", &["notice"]);
        notice.set_visible(false);

        let ask = gtk::Box::new(gtk::Orientation::Vertical, 8);
        ask.set_visible(false);

        let tabrow = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        tabrow.add_css_class("tabs");
        tabrow.set_homogeneous(true);
        tabrow.set_accessible_role(gtk::AccessibleRole::TabList);
        let tabs: Vec<(Tab, gtk::Button)> = Tab::ALL
            .iter()
            .map(|t| {
                let b = gtk::Button::builder()
                    .label(t.label())
                    .accessible_role(gtk::AccessibleRole::Tab)
                    .build();
                b.set_focus_on_click(false);
                tabrow.append(&b);
                (*t, b)
            })
            .collect();

        let content = gtk::Box::new(gtk::Orientation::Vertical, 10);
        let scroll = gtk::ScrolledWindow::new();
        scroll.set_hscrollbar_policy(gtk::PolicyType::Never);
        scroll.set_propagate_natural_height(true);
        scroll.set_child(Some(&content));

        let foot = wrapped("", &["foot"]);
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 12);
        panel.add_css_class("panel");
        panel.append(&header);
        panel.append(&notice);
        panel.append(&ask);
        panel.append(&tabrow);
        panel.append(&scroll);
        panel.append(&foot);
        let spring = Spring::new(&panel, Motion::PANEL);
        let stage = Stage::new(
            &spring,
            cfg.drawer.width,
            cfg.drawer.max_height,
            cfg.drawer.gap,
        );
        if !layer {
            // A plain window the panel is centered in.
            window.set_default_size(cfg.drawer.width as i32 + 120, 1000);
        }
        window.set_child(Some(&stage));
        let outside = layer.then(|| Outside::new(&window, "tablet"));
        let d = Rc::new(Drawer {
            window,
            outside,
            tx,
            stage,
            spring,
            visible: Cell::new(false),
            snap: RefCell::new(None),
            cfg: RefCell::new(cfg),
            tab: Cell::new(Tab::Now),
            built: RefCell::new(String::new()),
            lamp,
            sub,
            chip,
            notice,
            foot,
            lost: Cell::new(None),
            heard: Cell::new(0.0),
            tabbing: Cell::new(false),
            unfocused: Cell::new(false),
            again: RefCell::new(None),
            down: RefCell::new(HashSet::new()),
            since: RefCell::new(HashMap::new()),
            drawn: RefCell::new(HashSet::new()),
            message: RefCell::new(None),
            message_timer: RefCell::new(None),
            ask,
            tabs,
            content,
            tickers: RefCell::new(vec![]),
            graphs: Rc::new(RefCell::new(HashMap::new())),
            areas: RefCell::new(vec![]),
        });
        d.connect();
        d
    }

    fn connect(self: &Rc<Self>) {
        {
            let w = Rc::downgrade(self);
            self.stage.connect_outside(move || {
                if let Some(d) = w.upgrade() {
                    d.hide();
                }
            });
            if let Some(outside) = &self.outside {
                let w = Rc::downgrade(self);
                outside.connect(move || {
                    if let Some(d) = w.upgrade() {
                        d.hide();
                    }
                });
            }
            let w = Rc::downgrade(self);
            self.stage.connect_placed(move |(x, y)| {
                if let Some(d) = w.upgrade() {
                    d.spring.set_origin(x, y);
                    if let Some(o) = &d.outside {
                        o.placed(d.stage.rect());
                    }
                }
            });
        }
        for (tab, b) in &self.tabs {
            let w = Rc::downgrade(self);
            let tab = *tab;
            b.connect_clicked(move |_| {
                if let Some(d) = w.upgrade() {
                    d.set_tab(tab);
                }
            });
        }
        {
            let keys = gtk::EventControllerKey::new();
            // Before whatever has the focus: a button GTK focused by itself
            // must not swallow Enter.
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let w = Rc::downgrade(self);
            keys.connect_key_pressed(move |_, key, _, mods| {
                let Some(d) = w.upgrade() else {
                    return glib::Propagation::Proceed;
                };
                d.key(key, mods)
            });
            let w = Rc::downgrade(self);
            keys.connect_key_released(move |_, key, _, _| {
                if let Some(d) = w.upgrade() {
                    d.down.borrow_mut().remove(&key.to_lower());
                }
            });
            self.window.add_controller(keys);
            // A key let go of elsewhere is never heard of here.
            let w = Rc::downgrade(self);
            self.window.connect_is_active_notify(move |_| {
                if let Some(d) = w.upgrade() {
                    d.down.borrow_mut().clear();
                }
            });
        }
        let w = Rc::downgrade(self);
        glib::timeout_add_local(Duration::from_secs(1), move || {
            let Some(d) = w.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if d.visible.get() {
                d.tick();
            }
            glib::ControlFlow::Continue
        });
    }

    pub fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::OtherDrawerOpened => self.hide(),
            Msg::Event(Event::Snapshot { snapshot }) => {
                *self.snap.borrow_mut() = Some(*snapshot);
                self.heard.set(tablet_core::now());
                if self.lost.take().is_some() {
                    self.built.borrow_mut().clear();
                }
                if self.visible.get() {
                    self.render();
                }
            }
            Msg::Lost => self.lose(),
            Msg::Event(Event::Show { anchor, tab }) => self.show(anchor, tab),
            Msg::Event(Event::Toggle { anchor, tab }) => {
                if self.visible.get() {
                    self.hide();
                } else if !self.swallow_toggle() {
                    self.show(anchor, tab);
                }
            }
            Msg::Event(Event::Hide) => self.hide(),
            Msg::Event(Event::Quit) => self.quit(),
            Msg::Restyle => {
                crate::linux::apply_styles();
                // A broken config leaves the last one that worked.
                if let Ok(cfg) = Config::read() {
                    let cfg = cfg.unwrap_or_default();
                    self.stage.set_geometry(
                        cfg.drawer.width,
                        cfg.drawer.max_height,
                        cfg.drawer.gap,
                    );
                    *self.cfg.borrow_mut() = cfg;
                }
                self.built.borrow_mut().clear();
                if self.visible.get() {
                    self.render();
                }
            }
            Msg::Error(e) => self.flash(e, true),
            Msg::Said(m) => self.flash(m, false),
        }
    }

    fn send(&self, req: Request) {
        send_with(&self.tx, req);
    }

    /// Draws the panel for `snap` on `tab` into a PNG, then quits.
    pub fn shoot(
        self: &Rc<Self>,
        out: String,
        snap: Option<Snapshot>,
        tab: Option<String>,
        app: gtk::Application,
    ) {
        *self.snap.borrow_mut() = snap;
        self.show(None, Some(tab.unwrap_or_else(|| "now".into())));
        // Holds the drawer: nothing else does in this mode.
        let d = self.clone();
        glib::timeout_add_local_once(Duration::from_millis(1200), move || {
            d.spring.settle();
            d.tick();
            // Take the first frame GTK has a picture of (the clocks keep
            // invalidating it), trying for a few seconds.
            let tries = Rc::new(Cell::new(0));
            glib::timeout_add_local(Duration::from_millis(100), move || {
                let widget: gtk::Widget = d.spring.clone().upcast();
                let (wd, ht) = (widget.width(), widget.height());
                let paintable = gtk::WidgetPaintable::new(Some(&widget));
                let snapshot = gtk::Snapshot::new();
                paintable.snapshot(&snapshot, wd as f64, ht as f64);
                tries.set(tries.get() + 1);
                match (
                    snapshot.to_node(),
                    widget.native().and_then(|n| n.renderer()),
                ) {
                    (Some(node), Some(renderer)) => {
                        let tex = renderer.render_texture(&node, None);
                        match tex.save_to_png(&out) {
                            Ok(()) => println!("{out} {wd}x{ht}"),
                            Err(e) => eprintln!("tablet-board: {e}"),
                        }
                    }
                    _ if tries.get() < 50 => return glib::ControlFlow::Continue,
                    _ => eprintln!("tablet-board: nothing to draw ({wd}x{ht})"),
                }
                app.quit();
                glib::ControlFlow::Break
            });
        });
    }

    fn flash(self: &Rc<Self>, text: String, error: bool) {
        self.again.borrow_mut().take();
        *self.message.borrow_mut() = Some((text, error));
        if let Some(id) = self.message_timer.borrow_mut().take() {
            id.remove();
        }
        let w = Rc::downgrade(self);
        let lasts = if error { ERROR_FOR } else { NOTICE_FOR };
        let id = glib::timeout_add_local_once(lasts, move || {
            let Some(d) = w.upgrade() else { return };
            d.message_timer.borrow_mut().take();
            d.message.borrow_mut().take();
            d.render_notice();
        });
        *self.message_timer.borrow_mut() = Some(id);
        self.render_notice();
    }

    /// There is no daemon behind this any more. What is shown stays, as what
    /// it is: the last there was.
    fn lose(self: &Rc<Self>) {
        if self.lost.get().is_none() {
            let at = self.heard.get();
            self.lost
                .set(Some(if at > 0.0 { at } else { tablet_core::now() }));
            self.built.borrow_mut().clear();
            if self.visible.get() {
                self.render();
            }
        }
    }

    /// The notice line: no daemon, else a command's message while it lasts,
    /// else a broken config or openvpn3.
    fn render_notice(&self) {
        let (config, broken) = self
            .snap
            .borrow()
            .as_ref()
            .map(|s| {
                let held = s.profiles.iter().any(|p| p.phase == Phase::Held);
                (
                    s.config_error.clone(),
                    (held && s.doctor.broken()).then(|| s.doctor.summary()),
                )
            })
            .unwrap_or_default();
        let message = self.message.borrow().clone();
        let (text, error) = match (self.lost.get(), message, config, broken) {
            (_, Some((m, err)), _, _) => (m, err),
            (Some(at), None, _, _) => (
                format!(
                    "The Tablet daemon is not answering. This is from {}.",
                    when(at, tablet_core::now())
                ),
                true,
            ),
            (None, None, Some(e), _) => (
                format!("Config problem, using the last one that worked: {e}"),
                true,
            ),
            (None, None, None, Some(b)) => (
                format!("This tunnel goes on, but a new one would not start: {b}"),
                true,
            ),
            (None, None, None, None) => (String::new(), false),
        };
        self.notice.set_visible(!text.is_empty());
        self.notice.remove_css_class("error");
        if error {
            self.notice.add_css_class("error");
        }
        self.notice.set_label(&text);
    }

    fn key(self: &Rc<Self>, key: gdk::Key, mods: gdk::ModifierType) -> glib::Propagation {
        use gdk::ModifierType as M;
        match key {
            gdk::Key::Tab
            | gdk::Key::ISO_Left_Tab
            | gdk::Key::Up
            | gdk::Key::Down
            | gdk::Key::Left
            | gdk::Key::Right => {
                self.tabbing.set(true);
                self.unfocused.set(false);
                return glib::Propagation::Proceed;
            }
            gdk::Key::Escape => {
                self.hide();
                return glib::Propagation::Stop;
            }
            _ => {}
        }
        // Held down it repeats, and acts once.
        if !self.down.borrow_mut().insert(key.to_lower()) {
            return glib::Propagation::Stop;
        }
        // Ctrl+R is not r.
        if mods.intersects(M::CONTROL_MASK | M::ALT_MASK | M::SUPER_MASK | M::META_MASK) {
            return glib::Propagation::Proceed;
        }
        let Some(s) = self.snap.borrow().clone() else {
            return glib::Propagation::Proceed;
        };
        let live = self.lost.get().is_none();
        match key {
            gdk::Key::Return | gdk::Key::KP_Enter => {
                let on_button = self.tabbing.get()
                    && gtk::prelude::GtkWindowExt::focus(&self.window)
                        .is_some_and(|w| w.is::<gtk::Button>());
                if on_button {
                    return glib::Propagation::Proceed;
                }
                if live
                    && !self.unfocused.get()
                    && let Some(a) = view::primary(&s)
                    && self.settled(&primary_name(&a))
                {
                    self.send(a.request);
                }
            }
            gdk::Key::n if live => {
                if let Some(a) = s.asks.iter().find(|a| !a.accepted)
                    && self.settled(&format!("ask:{}:no", a.id))
                {
                    self.send(Request::Answer {
                        id: a.id,
                        connect: false,
                    });
                }
            }
            gdk::Key::r if live => self.reconnect_key(&s),
            gdk::Key::k if live => self.check(None),
            gdk::Key::_1 => self.set_tab(Tab::Now),
            gdk::Key::_2 => self.set_tab(Tab::Checks),
            gdk::Key::_3 => self.set_tab(Tab::Doctor),
            gdk::Key::_4 => self.set_tab(Tab::History),
            _ => return glib::Propagation::Proceed,
        }
        glib::Propagation::Stop
    }

    /// `r`: reconnects what is in trouble at once, and a tunnel that works
    /// with a second press.
    fn reconnect_key(self: &Rc<Self>, s: &Snapshot) {
        let Some((name, ask_first)) = view::reconnect_key(s) else {
            return;
        };
        if ask_first && !self.pressed_again(&name, "Press r again") {
            return;
        }
        self.send(Request::Reconnect {
            profile: Some(name),
        });
    }

    /// Whether reconnecting a tunnel that works was asked for twice. Asks for
    /// the second time when not.
    fn pressed_again(self: &Rc<Self>, name: &str, how: &str) -> bool {
        let now = tablet_core::now();
        let again = self.again.borrow_mut().take();
        if again.is_some_and(|(n, at)| n == name && now - at <= AGAIN_FOR) {
            return true;
        }
        self.flash(format!("{how} to reconnect {name}"), false);
        *self.again.borrow_mut() = Some((name.to_string(), now));
        false
    }

    /// The press before this one was so short ago that they are one.
    fn just_pressed(&self, name: &str) -> bool {
        self.again
            .borrow()
            .as_ref()
            .is_some_and(|(n, at)| n == name && tablet_core::now() - at < SETTLES.as_secs_f64())
    }

    /// Exits, leaving nothing behind in the compositor.
    fn quit(&self) {
        if let Some(o) = &self.outside {
            o.shutdown();
        }
        std::process::exit(0)
    }

    /// Notes what is on offer now. What was not a moment ago is not meant by
    /// a press that was on its way when it came.
    fn offer(&self, name: &str) {
        self.since
            .borrow_mut()
            .entry(name.to_string())
            .or_insert_with(Instant::now);
    }

    /// `name` has been on offer long enough to be what a press was for.
    fn settled(&self, name: &str) -> bool {
        self.since
            .borrow()
            .get(name)
            .is_some_and(|at| at.elapsed() >= SETTLES)
    }

    fn check(self: &Rc<Self>, profile: Option<String>) {
        self.flash("checking\u{2026}".into(), false);
        // The reply is the snapshot, which arrives on its own; only an
        // error needs saying.
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let msg = match tablet_core::protocol::request(&Request::Check { profile }) {
                Ok(r) => match r.error {
                    Some(e) => Msg::Error(e),
                    None => Msg::Said("checked".into()),
                },
                Err(e) => Msg::Error(format!("{e:#}")),
            };
            let _ = tx.send_blocking(msg);
        });
    }

    fn set_tab(self: &Rc<Self>, tab: Tab) {
        if self.tab.replace(tab) != tab {
            self.built.borrow_mut().clear();
            self.render();
        }
    }

    fn show(self: &Rc<Self>, anchor: Option<Anchor>, tab: Option<String>) {
        if let Some(o) = &self.outside {
            o.opened();
        }
        if let Some(name) = anchor.as_ref().and_then(|a| a.monitor.clone())
            && let Some(m) = find_monitor(&name)
        {
            self.window.set_monitor(Some(&m));
        }
        self.spring.set_motion(Motion {
            // Out of the bar, whichever edge it is on.
            from_dy: match anchor.as_ref().map(|a| a.edge) {
                Some(bar_anchor::Edge::Top) => -Motion::PANEL.from_dy,
                Some(bar_anchor::Edge::Left | bar_anchor::Edge::Right) => 0.0,
                _ => Motion::PANEL.from_dy,
            },
            ..Motion::PANEL
        });
        self.stage.set_anchor(anchor);
        let was_visible = self.visible.replace(true);
        // Open on the tab that was asked for, else on what needs you:
        // openvpn3's health when it is broken, else Now.
        let asked = tab.as_deref().and_then(Tab::named);
        if !was_visible {
            bar_anchor::drawers::opened("tablet");
            let broken = self
                .snap
                .borrow()
                .as_ref()
                .is_some_and(|s| s.lamp == "broken");
            self.tab
                .set(asked.unwrap_or(if broken { Tab::Doctor } else { Tab::Now }));
            self.built.borrow_mut().clear();
            self.tabbing.set(false);
            self.unfocused.set(false);
            self.again.borrow_mut().take();
            self.down.borrow_mut().clear();
            self.since.borrow_mut().clear();
            // A minute with a hole in it is not a minute.
            let now = tablet_core::now();
            self.graphs.borrow_mut().retain(|_, t| now - t.at < 5.0);
        }
        self.render();
        self.window.set_visible(true);
        self.window.present();
        if !was_visible {
            // GTK focuses the first button by itself; nothing is focused
            // until you move there.
            gtk::prelude::GtkWindowExt::set_focus(&self.window, None::<&gtk::Widget>);
        }
        if !was_visible {
            self.spring.play_in(0);
            send_quiet(Request::BoardVisible { visible: true });
        }
    }

    /// Whether a toggle is the rest of the click on the bar icon that closed
    /// the drawer.
    fn swallow_toggle(&self) -> bool {
        self.outside.as_ref().is_some_and(|o| o.swallow_toggle())
    }

    fn hide(self: &Rc<Self>) {
        if !self.visible.replace(false) {
            return;
        }
        if let Some(o) = &self.outside {
            o.closing();
        }
        let w = Rc::downgrade(self);
        self.spring.play_out(move || {
            if let Some(d) = w.upgrade()
                && !d.visible.get()
            {
                d.window.set_visible(false);
            }
        });
        send_quiet(Request::BoardVisible { visible: false });
    }

    /// Every second while open: samples the tunnels' traffic, redraws the
    /// graphs and moves the clocks.
    fn tick(self: &Rc<Self>) {
        if self.lost.get().is_none()
            && self.heard.get() > 0.0
            && tablet_core::now() - self.heard.get() > QUIET_FOR
        {
            self.lose();
            return;
        }
        let devices: Vec<String> = self
            .snap
            .borrow()
            .as_ref()
            .map(|s| {
                s.profiles
                    .iter()
                    .filter_map(|p| p.session.as_ref().map(|x| x.device.clone()))
                    .filter(|d| !d.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        {
            let mut g = self.graphs.borrow_mut();
            for dev in &devices {
                if let Some(b) = device_bytes(dev) {
                    g.entry(dev.clone()).or_default().sample(b);
                }
            }
        }
        for a in self.areas.borrow().iter() {
            a.queue_draw();
        }
        // The clocks stop with the daemon.
        let now = self.lost.get().unwrap_or_else(tablet_core::now);
        for t in self.tickers.borrow().iter() {
            t.label.set_label(&(t.text)(now));
        }
    }

    fn render(self: &Rc<Self>) {
        let Some(s) = self.snap.borrow().clone() else {
            return;
        };
        self.render_header(&s);
        self.render_notice();
        let primary = view::primary(&s).map(|a| primary_name(&a));
        self.since
            .borrow_mut()
            .retain(|n, _| !n.starts_with(PRIMARY) || Some(n) == primary.as_ref());
        if let Some(n) = &primary {
            self.offer(n);
        }
        for (tab, b) in &self.tabs {
            let on = *tab == self.tab.get();
            if on {
                b.add_css_class("on");
            } else {
                b.remove_css_class("on");
            }
            b.update_state(&[gtk::accessible::State::Selected(Some(on))]);
            if *tab == Tab::Doctor {
                if s.doctor.broken() {
                    b.add_css_class("alert");
                } else {
                    b.remove_css_class("alert");
                }
            }
        }
        // Rebuild only when something shown changed: rebuilding resets
        // hover and focus.
        let sig = signature(&s, self.tab.get());
        if *self.built.borrow() == sig {
            return;
        }
        *self.built.borrow_mut() = sig;
        let focused = gtk::prelude::GtkWindowExt::focus(&self.window)
            .map(|w| w.widget_name().to_string())
            .filter(|n| n.contains(':'));
        self.tickers.borrow_mut().clear();
        self.areas.borrow_mut().clear();
        self.drawn.borrow_mut().clear();
        self.render_ask(&s);
        clear(&self.content);
        match self.tab.get() {
            Tab::Now => self.render_now(&s),
            Tab::Checks => self.render_checks(&s),
            Tab::Doctor => self.render_doctor(&s),
            Tab::History => self.render_history(&s),
        }
        if let Some(name) = focused {
            // Back on the same button, or on none: never on its neighbor.
            let same = named(&self.ask, &name).or_else(|| named(&self.content, &name));
            if same.is_none_or(|w| !w.grab_focus()) {
                gtk::prelude::GtkWindowExt::set_focus(&self.window, None::<&gtk::Widget>);
                self.unfocused.set(true);
            }
        }
        {
            let drawn = self.drawn.borrow();
            self.since
                .borrow_mut()
                .retain(|n, _| n.starts_with(PRIMARY) || drawn.contains(n));
        }
        self.tick();
    }

    fn render_header(&self, s: &Snapshot) {
        let (class, chip) = match self.lost.get() {
            Some(_) => ("off", "offline".to_string()),
            None => (lamp_class(&s.lamp), view::chip(s)),
        };
        set_state(&self.lamp, class);
        set_state(&self.chip, class);
        self.chip.set_label(&chip);
        self.lamp
            .update_property(&[gtk::accessible::Property::Label(&chip)]);
        let mut sub = view::subtitle(s);
        if self.cfg.borrow().drawer.addresses
            && let Some(server) = view::subject(s)
                .and_then(|p| p.session.as_ref())
                .map(|x| x.server.as_str())
                .filter(|x| !x.is_empty())
        {
            sub.push_str(&format!(" \u{b7} {server}"));
        }
        self.sub.set_label(&sub);
        self.foot.set_label(&match self.lost.get() {
            Some(_) => "1-4 tabs \u{b7} Esc close".into(),
            None => view::footer(s),
        });
    }

    fn render_ask(self: &Rc<Self>, s: &Snapshot) {
        clear(&self.ask);
        self.ask.set_visible(!s.asks.is_empty());
        for a in s.asks.iter().filter(|a| a.accepted) {
            let who = if a.requester.is_empty() {
                "an agent"
            } else {
                &a.requester
            };
            self.ask.append(&wrapped(
                &format!("{who} is waiting for {}", a.profile),
                &["dim"],
            ));
        }
        let waiting: Vec<_> = s.asks.iter().filter(|a| !a.accepted).collect();
        let Some(a) = waiting.first() else {
            return;
        };
        let c = card(&["ask"]);
        let row = heading("AGENT ASKING", "");
        let elapsed = label("", &["t-label"]);
        let at = a.at;
        row.append(&elapsed);
        self.tickers.borrow_mut().push(Ticker {
            label: elapsed,
            text: Box::new(move |now| span(now - at)),
        });
        c.append(&row);
        let who = if a.requester.is_empty() {
            "An agent"
        } else {
            &a.requester
        };
        c.append(&wrapped(&format!("{who} wants {}", a.profile), &["title"]));
        if !a.command.is_empty() {
            c.append(&bounded(&format!("$ {}", a.command), &["mono"]));
        }
        if !a.cwd.is_empty() {
            let cwd = label(&format!("in {}", tilde(&a.cwd)), &["dim"]);
            cwd.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
            cwd.set_tooltip_text(Some(&a.cwd));
            c.append(&cwd);
        }
        if !a.reason.is_empty() {
            c.append(&bounded(
                &format!(
                    "\u{201c}{}\u{201d} (the agent's reason, unverified)",
                    a.reason
                ),
                &["dim"],
            ));
        }
        let btns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        btns.add_css_class("buttons");
        let id = a.id;
        btns.append(&self.button(
            &format!("ask:{id}:yes"),
            &view::Button {
                label: format!("Connect {}", a.profile),
                act: Act::Send(Request::Answer { id, connect: true }),
                primary: true,
                enabled: true,
                confirm: false,
            },
        ));
        btns.append(&self.button(
            &format!("ask:{id}:no"),
            &view::Button {
                label: "Not now".into(),
                act: Act::Send(Request::Answer { id, connect: false }),
                primary: false,
                enabled: true,
                confirm: false,
            },
        ));
        c.append(&btns);
        for more in waiting.iter().skip(1).take(3) {
            let who = if more.requester.is_empty() {
                "an agent"
            } else {
                &more.requester
            };
            c.append(&label(
                &format!("then {who} wants {}", more.profile),
                &["dim"],
            ));
        }
        if waiting.len() > 4 {
            c.append(&label(&format!("and {} more", waiting.len() - 4), &["dim"]));
        }
        self.ask.append(&c);
    }

    /// A button of the view. `name` tells it apart across rebuilds, so the
    /// focus stays on it.
    fn button(self: &Rc<Self>, name: &str, b: &view::Button) -> gtk::Button {
        let w = gtk::Button::with_label(&b.label);
        w.set_widget_name(name);
        w.set_focus_on_click(false);
        w.set_sensitive(b.enabled && self.lost.get().is_none());
        if b.primary {
            w.add_css_class("primary");
        }
        self.drawn.borrow_mut().insert(name.to_string());
        self.offer(name);
        let me = Rc::downgrade(self);
        let act = b.act.clone();
        let confirm = b.confirm;
        let name = name.to_string();
        w.connect_clicked(move |w| {
            let Some(d) = me.upgrade() else { return };
            // The second click of two, on what the first one brought here.
            if !d.settled(&name) {
                return;
            }
            match &act {
                // A double click is one press.
                Act::Send(Request::Reconnect { profile: Some(p) })
                    if confirm && (d.just_pressed(p) || !d.pressed_again(p, "Press again")) => {}
                Act::Send(req) => d.send(req.clone()),
                Act::Check(p) => d.check(Some(p.clone())),
                Act::Copy(text) => {
                    w.clipboard().set_text(text);
                    d.flash(format!("Copied: {text}"), false);
                }
            }
        });
        w
    }

    fn plain_button(self: &Rc<Self>, name: &str, text: &str, req: Request) -> gtk::Button {
        self.button(
            name,
            &view::Button {
                label: text.into(),
                act: Act::Send(req),
                primary: false,
                enabled: true,
                confirm: false,
            },
        )
    }

    /// A profile's row of buttons, or `None` when it has none.
    fn profile_buttons(self: &Rc<Self>, s: &Snapshot, p: &ProfileView) -> Option<gtk::Box> {
        let terminal = !self.cfg.borrow().doctor.terminal.trim().is_empty();
        let primary = view::primary(s);
        let list = view::buttons(p, primary.as_ref(), terminal);
        if list.is_empty() {
            return None;
        }
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.add_css_class("buttons");
        for b in &list {
            // By what it does: its label changes while it does it.
            let what = match &b.act {
                Act::Send(Request::Disconnect { .. }) => "end",
                Act::Send(Request::Reconnect { .. }) => "reconnect",
                Act::Check(_) => "check",
                Act::Copy(_) => "copy",
                Act::Send(_) => b.label.as_str(),
            };
            row.append(&self.button(&format!("{}:{what}", p.name), b));
        }
        Some(row)
    }

    fn render_now(self: &Rc<Self>, s: &Snapshot) {
        if s.profiles.is_empty() && s.config_error.is_some() {
            let c = card(&[]);
            c.append(&wrapped(
                "The config cannot be used, so there are no profiles. Fix what it says above; it is read again when you save it.",
                &[],
            ));
            self.content.append(&c);
        } else if s.profiles.is_empty() {
            let c = card(&[]);
            c.append(&wrapped(
                "No profiles yet. Add a [[profile]] with a name and its .ovpn file to ~/.config/tablet/config.toml, and this is where you connect it.",
                &[],
            ));
            self.content.append(&c);
        }
        // One card for each profile there is something to say about; the
        // others are a line each, unless there is only the one.
        let quiet = |p: &ProfileView| p.phase == Phase::Off && s.profiles.len() > 1;
        for p in view::ordered(s).into_iter().filter(|p| !quiet(p)) {
            self.content.append(&self.profile_card(s, p));
        }
        for o in &s.others {
            let c = card(&[]);
            c.append(&heading("SESSION WITHOUT A PROFILE", ""));
            c.append(&wrapped(&o.config_name, &["mono"]));
            c.append(&wrapped(&o.status.describe(), &["dim"]));
            let btns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            btns.add_css_class("buttons");
            btns.append(&self.plain_button(
                &format!("{}:end", o.path),
                "Disconnect",
                Request::Disconnect {
                    profile: None,
                    session: Some(o.path.clone()),
                },
            ));
            c.append(&btns);
            self.content.append(&c);
        }
        let off: Vec<&ProfileView> = s.profiles.iter().filter(|p| quiet(p)).collect();
        if !off.is_empty() {
            let c = card(&[]);
            c.append(&heading("OFF", ""));
            for p in off {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
                let l = label(&p.name, &[]);
                l.set_hexpand(true);
                l.set_tooltip_text(Some(&p.ovpn));
                row.append(&l);
                if let Some(b) = self.profile_buttons(s, p) {
                    row.append(&b);
                }
                c.append(&row);
            }
            self.content.append(&c);
        }
    }

    fn profile_card(self: &Rc<Self>, s: &Snapshot, p: &ProfileView) -> gtk::Box {
        let c = card(&[phase_class(p.phase)]);
        let name = if p.default {
            format!("{} \u{b7} DEFAULT", p.name.to_uppercase())
        } else {
            p.name.to_uppercase()
        };
        let head = heading(&name, "");
        if p.phase == Phase::Off {
            head.append(&label(p.phase.label(), &["t-label", "phase", "off"]));
        }
        c.append(&head);

        if let Some(text) = view::headline(p, tablet_core::now()) {
            let big = label(&text, &["big", phase_class(p.phase)]);
            let view = p.clone();
            self.tickers.borrow_mut().push(Ticker {
                label: big.clone(),
                text: Box::new(move |now| view::headline(&view, now).unwrap_or_default()),
            });
            c.append(&big);
        }

        if let Some(sess) = &p.session {
            let mut bits = vec![];
            if !sess.device.is_empty() {
                bits.push(sess.device.clone());
            }
            if let Some((proto, host, port)) = &sess.transport {
                if self.cfg.borrow().drawer.addresses {
                    bits.push(format!("{proto} {host}:{port}"));
                } else if !proto.is_empty() {
                    bits.push(proto.clone());
                }
            }
            match p.connected_at {
                Some(at) if p.phase != Phase::Held => {
                    bits.push(format!("connected {}", when(at, tablet_core::now())));
                }
                _ if sess.created > 0.0 => bits.push(format!(
                    "session from {}",
                    when(sess.created, tablet_core::now())
                )),
                _ => {}
            }
            if !bits.is_empty() {
                c.append(&label(&bits.join(" \u{b7} "), &["dim"]));
            }
        } else if p.phase == Phase::Off {
            let file = label(&p.ovpn, &["dim", "mono"]);
            file.set_ellipsize(gtk::pango::EllipsizeMode::Start);
            file.set_tooltip_text(Some(&p.ovpn));
            c.append(&file);
        }
        if let Some(r) = &p.reason
            && p.phase != Phase::Held
        {
            c.append(&wrapped(r, &["reason", phase_class(p.phase)]));
        }
        if p.phase == Phase::SignIn && !p.signin_page {
            c.append(&wrapped(
                &format!(
                    "openvpn3 wants a username, a password, a code or a card, and asks for it in a terminal: {}",
                    view::SIGN_IN_BY_HAND
                ),
                &["reason"],
            ));
        }
        if p.phase == Phase::Held {
            let found = p.checks.as_ref().and_then(|ch| p.health.describe(ch));
            let text = match (found, &p.checks, p.health) {
                (Some(f), _, _) => Some((f, "wait")),
                (None, None, _) => Some(("not checked yet".into(), "dim")),
                (None, Some(_), tablet_core::checks::Health::Unchecked) => {
                    Some(("no probes, so nothing proves that it works".into(), "dim"))
                }
                _ => None,
            };
            if let Some((t, class)) = text {
                c.append(&wrapped(&t, &["reason", class]));
            }
        }

        // Traffic, while there is a device to read.
        if let Some(dev) = p
            .session
            .as_ref()
            .map(|x| x.device.clone())
            .filter(|d| !d.is_empty())
            && p.phase.up()
        {
            c.append(&self.graph(&dev));
            let stats = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            let down = label("", &["num"]);
            let up = label("", &["num", "dim"]);
            let heard = label("", &["num", "dim"]);
            heard.set_hexpand(true);
            heard.set_xalign(1.0);
            stats.append(&down);
            stats.append(&up);
            stats.append(&heard);
            let g = self.graphs.clone();
            let dev2 = dev.clone();
            self.tickers.borrow_mut().push(Ticker {
                label: down,
                text: Box::new(move |_| {
                    let (i, _) = g
                        .borrow()
                        .get(&dev2)
                        .map(|t| t.latest())
                        .unwrap_or_default();
                    format!("\u{2193} {}", rate(i))
                }),
            });
            let g = self.graphs.clone();
            let dev3 = dev.clone();
            self.tickers.borrow_mut().push(Ticker {
                label: up,
                text: Box::new(move |_| {
                    let (_, o) = g
                        .borrow()
                        .get(&dev3)
                        .map(|t| t.latest())
                        .unwrap_or_default();
                    format!("\u{2191} {}", rate(o))
                }),
            });
            let quiet = p.silent_for;
            let checked = p
                .checks
                .as_ref()
                .map(|ch| (ch.at, ch.probes.len(), ch.failed()));
            self.tickers.borrow_mut().push(Ticker {
                label: heard,
                text: Box::new(move |now| match (quiet, checked) {
                    (Some(q), _) => format!("server silent {}", span(q)),
                    (None, Some((at, n, f))) if n > 0 => {
                        format!("{}/{n} probes ok {}", n - f, ago(now - at))
                    }
                    _ => String::new(),
                }),
            });
            c.append(&stats);
        }

        if let Some(b) = self.profile_buttons(s, p) {
            c.append(&b);
        }
        c
    }

    /// The last minute of a device's traffic: in as a filled area in the
    /// accent, out as a line.
    fn graph(&self, dev: &str) -> gtk::Overlay {
        let area = gtk::DrawingArea::new();
        area.add_css_class("graph");
        area.set_content_height(38);
        area.set_hexpand(true);
        let g = self.graphs.clone();
        let dev = dev.to_string();
        let over = gtk::Overlay::new();
        over.set_child(Some(&area));
        let peak = label("", &["dim", "peak", "num"]);
        peak.set_halign(gtk::Align::Start);
        peak.set_valign(gtk::Align::Start);
        over.add_overlay(&peak);
        {
            let (g, dev) = (self.graphs.clone(), dev.clone());
            self.tickers.borrow_mut().push(Ticker {
                label: peak,
                text: Box::new(move |_| {
                    g.borrow()
                        .get(&dev)
                        .map(|t| t.peak())
                        .filter(|p| *p > 0.0)
                        .map(|p| format!("last minute, peak {}", rate(p)))
                        .unwrap_or_else(|| "last minute".into())
                }),
            });
        }
        area.set_draw_func(move |area, cr, w, h| {
            let (w, h) = (w as f64, h as f64);
            let fg = area.color();
            // The floor, so an empty graph is one that is quiet.
            cr.set_line_width(1.0);
            cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.25);
            cr.move_to(0.0, h - 0.5);
            cr.line_to(w, h - 0.5);
            let _ = cr.stroke();
            let graphs = g.borrow();
            let Some(t) = graphs.get(&dev) else { return };
            let pts: Vec<(f64, f64)> = t.rates.iter().copied().collect();
            if pts.len() < 2 {
                return;
            }
            let top = pts
                .iter()
                .map(|(i, o)| i.max(*o))
                .fold(1024.0_f64, f64::max)
                * 1.15;
            let step = w / (GRAPH_SECS - 1) as f64;
            let x0 = w - step * (pts.len() - 1) as f64;
            let y = |v: f64| h - 1.0 - (v / top) * (h - 3.0);
            cr.move_to(x0, h);
            for (i, (rx, _)) in pts.iter().enumerate() {
                cr.line_to(x0 + step * i as f64, y(*rx));
            }
            cr.line_to(w, h);
            cr.close_path();
            cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.22);
            let _ = cr.fill();
            cr.set_line_width(1.5);
            cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.95);
            for (i, (rx, _)) in pts.iter().enumerate() {
                let x = x0 + step * i as f64;
                if i == 0 {
                    cr.move_to(x, y(*rx));
                } else {
                    cr.line_to(x, y(*rx));
                }
            }
            let _ = cr.stroke();
            cr.set_line_width(1.0);
            cr.set_source_rgba(fg.red() as f64, fg.green() as f64, fg.blue() as f64, 0.45);
            for (i, (_, tx)) in pts.iter().enumerate() {
                let x = x0 + step * i as f64;
                if i == 0 {
                    cr.move_to(x, y(*tx));
                } else {
                    cr.line_to(x, y(*tx));
                }
            }
            let _ = cr.stroke();
        });
        self.areas.borrow_mut().push(area);
        over
    }

    fn render_checks(self: &Rc<Self>, s: &Snapshot) {
        let up: Vec<&ProfileView> = s
            .profiles
            .iter()
            .filter(|p| p.phase != Phase::Off)
            .collect();
        if up.is_empty() {
            let c = card(&[]);
            c.append(&wrapped("Nothing is connected. Checks run a few seconds after a tunnel comes up, every couple of minutes while it is up, after a resume, and when you press k.", &["dim"]));
            self.content.append(&c);
            return;
        }
        for p in up {
            let c = card(&[]);
            let row = heading(&format!("{} \u{b7} PROBES", p.name.to_uppercase()), "");
            let when_l = label("", &["t-label"]);
            row.append(&when_l);
            let at = p.checks.as_ref().map(|ch| ch.at);
            self.tickers.borrow_mut().push(Ticker {
                label: when_l,
                text: Box::new(move |now| match at {
                    Some(a) => format!("CHECKED {}", ago(now - a).to_uppercase()),
                    None => "NOT CHECKED YET".into(),
                }),
            });
            c.append(&row);
            match &p.checks {
                Some(ch) if !ch.probes.is_empty() => {
                    for pr in &ch.probes {
                        c.append(&probe_row(pr, &ch.device));
                    }
                }
                Some(_) => c.append(&wrapped("This profile names no probes; add some to tell a stale tunnel from an idle one.", &["dim"])),
                None => c.append(&label(
                    match (p.busy.as_deref(), p.phase) {
                        (Some("checking"), _) => "checking\u{2026}",
                        (_, Phase::Held | Phase::Stale) => "waiting for the first check",
                        _ => "nothing is checked while it is not connected",
                    },
                    &["dim"],
                )),
            }
            if let Some(ch) = &p.checks
                && let Some(dev) = p
                    .session
                    .as_ref()
                    .map(|x| x.device.as_str())
                    .filter(|d| !d.is_empty())
            {
                {
                    c.append(&heading(&format!("DNS ON {}", dev.to_uppercase()), ""));
                    match &ch.dns {
                        Some(dns) => {
                            let missing =
                                |what: &str| ch.dns_missing.iter().any(|m| m.contains(what));
                            for (have, what, right) in [
                                (&dns.servers, "resolver", "resolvers"),
                                (&dns.domains, "zone", "domains"),
                            ] {
                                if !have.is_empty() {
                                    c.append(&mark_row(
                                        (!missing(what)).then_some(true),
                                        &have.join(" "),
                                        right,
                                    ));
                                }
                            }
                            for m in &ch.dns_missing {
                                c.append(&mark_row(Some(false), &format!("missing {m}"), ""));
                            }
                            if dns.servers.is_empty()
                                && dns.domains.is_empty()
                                && ch.dns_missing.is_empty()
                            {
                                c.append(&label("nothing set, and nothing expected", &["dim"]));
                            }
                            if ch.dns_applied {
                                c.append(&label("Tablet set these itself (apply_dns)", &["dim"]));
                            }
                            if let Some(e) = &ch.dns_error {
                                c.append(&wrapped(e, &["reason", "bad"]));
                            }
                        }
                        None => c.append(&wrapped(
                            &match &ch.dns_unknown {
                                Some(why) => format!("not checked: {why}"),
                                None => "this profile names no resolvers or zones".into(),
                            },
                            &["dim"],
                        )),
                    }
                }
            }
            if let Some(sess) = &p.session {
                c.append(&heading("OPENVPN3'S COUNTERS", ""));
                c.append(&mark_row(
                    None,
                    &format!(
                        "{} in, {} out",
                        bytes(sess.stat("BYTES_IN") as f64),
                        bytes(sess.stat("BYTES_OUT") as f64)
                    ),
                    "transport",
                ));
                let (talks, text) = match (p.silent_for, p.phase) {
                    (Some(q), _) => (
                        Some(false),
                        format!("nothing from the server for {}", span(q)),
                    ),
                    (None, Phase::Held) => (Some(true), "the server is talking".into()),
                    _ => (None, "not up, so the server says nothing".into()),
                };
                c.append(&mark_row(talks, &text, ""));
                c.append(&mark_row(
                    None,
                    &format!(
                        "{} keepalive timeouts, {} reconnects",
                        sess.stat("KEEPALIVE_TIMEOUT"),
                        sess.stat("N_RECONNECT")
                    ),
                    "",
                ));
                if sess.stat("AUTH_FAILED") > 0 {
                    c.append(&mark_row(
                        (!p.phase.up()).then_some(false),
                        "the server refused a sign-in",
                        "AUTH_FAILED",
                    ));
                }
            }
            if matches!(p.phase, Phase::Held | Phase::Stale) {
                let checking = p.busy.as_deref() == Some("checking");
                let btns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
                btns.add_css_class("buttons");
                btns.append(&self.button(
                    &format!("{}:check", p.name),
                    &view::Button {
                        label: if checking {
                            "Checking\u{2026}".into()
                        } else {
                            "Check now".into()
                        },
                        act: Act::Check(p.name.clone()),
                        primary: false,
                        enabled: !checking,
                        confirm: false,
                    },
                ));
                c.append(&btns);
            }
            self.content.append(&c);
        }
    }

    fn render_doctor(self: &Rc<Self>, s: &Snapshot) {
        let d = &s.doctor;
        let c = card(&[if d.broken() { "bad" } else { "plain" }]);
        let row = heading("OPENVPN3", "");
        let (state, class) = if d.unsupported.is_some() {
            ("NO DRIVER", "off")
        } else if d.not_installed {
            ("NOT FOUND", "bad")
        } else if d.broken() {
            ("BROKEN", "bad")
        } else if !d.outdated.is_empty() {
            ("OUTDATED", "wait")
        } else if d.checked == 0 {
            ("NOT CHECKED", "off")
        } else {
            ("FINE", "held")
        };
        row.append(&label(state, &["t-label", "phase", class]));
        c.append(&row);
        c.append(&wrapped(&d.summary(), &[]));
        if d.at > 0.0 {
            c.append(&label(&format!("looked {}", when(d.at, s.now)), &["dim"]));
        }
        for (bin, lib) in &d.missing {
            let short = bin.rsplit('/').next().unwrap_or(bin);
            c.append(&mark_row(Some(false), lib, short));
        }
        if d.broken() {
            c.append(&wrapped(
                "A library openvpn3 was built against is gone, usually after a system update. Rebuild or reinstall openvpn3; an AUR build needs `paru -S --rebuild openvpn3`.",
                &["dim"],
            ));
        }
        for svc in &d.outdated {
            c.append(&mark_row(None, svc, "old binary"));
        }
        if !d.outdated.is_empty() {
            c.append(&wrapped("These openvpn3 services still run code that has been replaced. They restart when idle; the next session may need them restarted (`sudo pkill -f openvpn3-service-`).", &["dim"]));
        }
        let btns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        btns.add_css_class("buttons");
        if d.broken() && !self.cfg.borrow().doctor.repair.trim().is_empty() {
            btns.append(&self.button(
                "doctor:repair",
                &view::Button {
                    label: "Repair".into(),
                    act: Act::Send(Request::Repair),
                    primary: view::primary(s).is_none_or(|a| a.short != "accept"),
                    enabled: true,
                    confirm: false,
                },
            ));
        }
        btns.append(&self.plain_button("doctor:look", "Look again", Request::Doctor));
        c.append(&btns);
        self.content.append(&c);

        let cfgc = card(&[]);
        cfgc.append(&heading("SETUP", ""));
        match &s.config_error {
            Some(e) => cfgc.append(&mark_row(Some(false), e, "config")),
            None => cfgc.append(&mark_row(
                Some(true),
                &format!(
                    "{} profile{}",
                    s.profiles.len(),
                    if s.profiles.len() == 1 { "" } else { "s" }
                ),
                "config",
            )),
        }
        cfgc.append(&mark_row(
            s.openvpn3.then_some(true),
            if s.openvpn3 {
                "session manager running"
            } else {
                "session manager idle (starts with a session)"
            },
            "",
        ));
        self.content.append(&cfgc);
    }

    fn render_history(&self, s: &Snapshot) {
        let c = card(&[]);
        c.append(&heading("WHAT HAPPENED", "NEWEST FIRST"));
        if s.history.is_empty() {
            c.append(&label("Nothing yet.", &["dim"]));
        }
        for e in &s.history {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let class = match e.what.as_str() {
                "connected" | "reconnected" | "recovered" | "repaired" => "held",
                "stale" => "stale",
                "failed" | "dropped" | "broken" => "bad",
                "reconnecting" | "signin" => "wait",
                _ => "off",
            };
            let who = if e.profile.is_empty() {
                "openvpn3"
            } else {
                &e.profile
            };
            let w = label(
                &format!("{who} {}", tablet_core::text::happened(&e.what)),
                &["what", class],
            );
            w.set_hexpand(true);
            row.append(&w);
            row.append(&label(&when(e.at, s.now), &["dim", "num"]));
            c.append(&row);
            if !e.detail.is_empty() {
                c.append(&wrapped(&e.detail, &["dim", "reason"]));
            }
        }
        self.content.append(&c);
    }
}

/// The names under which what Enter does is on offer.
const PRIMARY: &str = "primary:";

fn primary_name(a: &view::Action) -> String {
    format!(
        "{PRIMARY}{}",
        serde_json::to_string(&a.request).unwrap_or_default()
    )
}

/// `/home/me/x` as `~/x`.
fn tilde(p: &str) -> String {
    tablet_core::paths::tilde(std::path::Path::new(p))
}

/// What the current tab shows, without the clock: when this is unchanged,
/// the tab is not rebuilt (tickers keep the times moving).
fn signature(s: &Snapshot, tab: Tab) -> String {
    let mut s = s.clone();
    s.now = 0.0;
    for p in &mut s.profiles {
        p.silent_for = p.silent_for.map(|q| (q / 15.0).floor());
        if let Some(sess) = &mut p.session {
            // Counters move all the time; the Checks tab shows them to the
            // nearest change of a whole unit at most.
            if tab != Tab::Checks {
                sess.stats.clear();
            } else {
                for v in sess.stats.values_mut() {
                    *v /= 100_000;
                }
            }
        }
    }
    for o in &mut s.others {
        o.stats.clear();
    }
    format!("{tab:?}{}", serde_json::to_string(&s).unwrap_or_default())
}
