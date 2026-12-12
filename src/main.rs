//! `bedrock`: an interactive SQL shell for one database file.

use std::{
    io::{self, IsTerminal},
    process::ExitCode,
};

use bedrock::{engine::Database, shell};

const USAGE: &str = "usage: bedrock <database-file>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let path = match args.as_slice() {
        [flag] if flag == "-h" || flag == "--help" => {
            println!(
                "{USAGE}\n\nOpens the file, creating it if needed, and runs SQL read from standard input."
            );
            return ExitCode::SUCCESS;
        }
        [path] if !path.starts_with('-') => path,
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    let mut db = match Database::open_or_create(path) {
        Ok(db) => db,
        Err(error) => {
            eprintln!("bedrock: cannot open {path}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let stdin = io::stdin();
    let interactive = stdin.is_terminal();
    if interactive {
        println!("Bedrock {}. Enter .help for help.", bedrock::version());
    }
    let result = shell::run(
        &mut db,
        stdin.lock(),
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
        interactive,
    );
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) if interactive => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("bedrock: {error}");
            ExitCode::FAILURE
        }
    }
}
