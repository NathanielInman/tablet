//! `tablet`: the Tablet daemon, CLI and waybar module.

mod cli;
mod daemon;
mod driver;
mod watch;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `tablet status | head` should end quietly. The daemon keeps Rust's
    // ignored SIGPIPE: a drawer or bar that goes away must not kill it.
    #[cfg(unix)]
    if !matches!(args.first().map(String::as_str), Some("daemon")) {
        // SAFETY: restores the default action before any thread starts.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    let code = match cli::run(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("tablet: {e:#}");
            1
        }
    };
    std::process::exit(code);
}
