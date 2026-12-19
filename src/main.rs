use jobshift::cli::{self, Cli};
use jobshift::error::Error;
use std::io::ErrorKind;

fn main() {
    let cli = Cli::parse();
    if let Err(err) = cli::run(cli) {
        if matches!(&err, Error::Io(io_err) if io_err.kind() == ErrorKind::BrokenPipe) {
            std::process::exit(0);
        }
        eprintln!("jobshift: {err}");
        std::process::exit(err.exit_code());
    }
}
