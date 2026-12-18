mod commands;

use clap::Parser;
use commands::{dispatch, Cli};

fn main() {
    let cli = Cli::parse();
    let exit_code = dispatch(cli);
    std::process::exit(exit_code as i32);
}
