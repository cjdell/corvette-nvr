use std::io;
use std::process::ExitCode;

fn main() -> ExitCode {
    corvette_nvr::run(
        std::env::args().skip(1),
        &mut io::stdout(),
        &mut io::stderr(),
    )
}
