//! Unified command-line entry point for Myriad.

const USAGE: &str = "\
myriad - native high-performance Coding & Cyber swarm agent

Usage:
  myriad [--help | --version]

Commands:
  (none yet)   Phase 0 skeleton; the daemon binary is `myriadd`.
";

fn main() {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("--version" | "-V") => println!("myriad {}", env!("CARGO_PKG_VERSION")),
        Some("--help" | "-h") | None => print!("{USAGE}"),
        Some(other) => {
            eprintln!("myriad: unknown argument `{other}`");
            eprintln!("try `myriad --help`");
            std::process::exit(2);
        }
    }
}
