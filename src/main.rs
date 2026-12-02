mod auth;
mod cdp;
mod chrome;
mod cli;
mod daemon;
mod json;
mod netguard;
mod util;
mod ws;

fn main() {
    if std::env::args().nth(1).as_deref() == Some("__daemon") {
        if let Err(e) = daemon::run_daemon() {
            eprintln!("{e}");
            std::process::exit(1);
        }
        return;
    }
    cli::run();
}
