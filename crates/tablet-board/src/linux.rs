//! Startup: the look, the daemon subscription, and a watch that reads
//! Tablet's config again when it changes. The startup steps every drawer
//! shares are bar-anchor's `boot`.

use crate::drawer::{Board, Msg};
use bar_anchor::link::{self, Link};
use bar_anchor::{boot, drawer, look};
use gtk::glib;
use gtk::prelude::*;
use tablet_core::config::Config;
use tablet_core::protocol::{Event, Request, SubKind};

/// Tablet's own widgets, over bar-anchor's shared look.
const APP_CSS: &str = include_str!("style.css");

/// Follows the daemon's board events on a thread, reconnecting forever. A
/// line this drawer cannot read is skipped.
fn follow(tx: async_channel::Sender<Msg>) {
    let sock = tablet_core::paths::socket_path();
    let hello = serde_json::to_string(&Request::Subscribe {
        kind: SubKind::Board,
    })
    .expect("a request is JSON");
    link::follow(
        "tablet-board",
        move || {
            // An impostor's socket would be believed about the VPN.
            if let Some(dir) = sock.parent() {
                tablet_core::paths::check_own(dir)?;
            }
            link::connect_unix(&sock, &hello)
        },
        |line| serde_json::from_str::<Event>(line).ok(),
        move |l| {
            let msg = match l {
                Link::Up => Msg::Up,
                Link::Event(e) => Msg::Event(e),
                Link::Down => Msg::Lost,
            };
            tx.send_blocking(msg).is_ok()
        },
    );
}

pub fn main() -> glib::ExitCode {
    if boot::version_flag("tablet-board", env!("CARGO_PKG_VERSION")) {
        return glib::ExitCode::SUCCESS;
    }
    // A dev build that was pointed away from the installed Tablet is another
    // drawer than its.
    if let Some(dir) = std::env::var_os("TABLET_RUNTIME_DIR")
        && std::env::var_os("BAR_ANCHOR_RUNTIME_DIR").is_none()
    {
        let dir = std::path::Path::new(&dir).join("bar-anchor");
        // SAFETY: nothing else runs yet.
        unsafe { std::env::set_var("BAR_ANCHOR_RUNTIME_DIR", dir) };
    }
    let app = boot::application("io.github.nathanielinman.Tablet");
    // `--shot <png> <snapshot.json> [tab]`: draws the panel for a saved
    // snapshot into a PNG and exits, without a layer surface (for checking
    // the layout under a headless backend such as broadway).
    let args: Vec<String> = std::env::args().collect();
    let shot = args
        .iter()
        .position(|a| a == "--shot")
        .map(|i| args[i + 1..].to_vec());
    boot::on_activate_once(&app, move |app| {
        if shot.is_none() && !drawer::layer_shell_available() {
            eprintln!("tablet-board: this compositor does not support wlr-layer-shell");
        }
        let (tx, rx) = async_channel::unbounded::<Msg>();
        // One drawer open at a time across the apps: another app's drawer
        // opening closes this one. Not boot::join_drawers: a drawer that
        // finds another one listening exits, and only the error says so.
        let drawers = if shot.is_none() {
            let tx = tx.clone();
            bar_anchor::drawers::listen("tablet", move || {
                let _ = tx.send_blocking(Msg::OtherDrawerOpened);
            })
            .inspect_err(|e| {
                eprintln!("tablet-board: {e}");
                // A daemon that was just started over did not know of the
                // drawer there is, which has what it was to show by now.
                if e.kind() == std::io::ErrorKind::AddrInUse {
                    std::process::exit(0);
                }
            })
            .ok()
        } else {
            None
        };
        let board = Board::new(app, tx.clone(), shot.is_some());
        // The drawers' shared look, Tablet's own widgets over it, and the
        // overrides in ~/.config/bar-anchor/style.css and Tablet's style.css.
        look::install(
            board.drawer().window(),
            "tablet",
            APP_CSS,
            Some(tablet_core::paths::style_file()),
        );
        look::set_font(Config::load().0.theme.font.as_deref());
        // A logout, an upgrade or Ctrl+C: give the mouse binds back first.
        boot::on_terminate({
            let (d, app) = (board.drawer().clone(), app.clone());
            move || d.quit(&app)
        });
        let watches = match &shot {
            Some(a) => {
                let out = a
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "tablet-board.png".into());
                let snap = a
                    .get(1)
                    .and_then(|f| std::fs::read_to_string(f).ok())
                    .and_then(|t| serde_json::from_str(&t).ok());
                board.shoot(out, snap, a.get(2).cloned(), app.clone());
                vec![]
            }
            None => {
                follow(tx.clone());
                let tx = tx.clone();
                boot::watch_files([tablet_core::paths::config_file()], move || {
                    let _ = tx.send_blocking(Msg::Config);
                })
            }
        };
        let b = board.clone();
        boot::run_loop(rx, (drawers, watches, board), move |msg| b.handle(msg));
    });
    app.run_with_args::<&str>(&[])
}
