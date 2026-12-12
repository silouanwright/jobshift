use clap::Parser;
use jobshift::cli::{self, Cli};

fn main() {
    let cli = Cli::parse();
    if let Err(err) = cli::run(cli) {
        eprintln!("jobshift: {err}");
        std::process::exit(err.exit_code());
    }
}
