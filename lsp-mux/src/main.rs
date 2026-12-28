mod call_hierarchy;
mod child;
mod code_actions;
mod completion;
mod hover_ext;
mod index;
mod inlay_hints;
mod mux;
mod project;
mod references;
mod rename;
mod rpc;
mod signature_help;
mod structure;
mod symbols;
mod type_hints;

use std::env;
use std::process::ExitCode;

fn print_help() {
    eprintln!(
        "aiken-lsp-mux {}\n\
         Multi-project LSP multiplexer wrapping `aiken lsp`.\n\n\
         USAGE:\n\
             aiken-lsp-mux [OPTIONS]\n\n\
         OPTIONS:\n\
             --stdio             Run over stdio (default)\n\
             --aiken <PATH>      Path to the `aiken` binary (also reads AIKEN_BIN)\n\
             -V, --version       Print version\n\
             -h, --help          Print help",
        env!("CARGO_PKG_VERSION")
    );
}

fn main() -> ExitCode {
    let mut aiken_bin: Option<String> = env::var("AIKEN_BIN").ok().filter(|s| !s.is_empty());
    let mut args = env::args().skip(1);

    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--stdio" => {}
            "--aiken" => {
                if let Some(path) = args.next() {
                    aiken_bin = Some(path);
                } else {
                    eprintln!("aiken-lsp-mux: --aiken requires a path argument");
                    return ExitCode::from(2);
                }
            }
            "-V" | "--version" => {
                println!("aiken-lsp-mux {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            "-h" | "--help" => {
                print_help();
                return ExitCode::SUCCESS;
            }
            other => {
                if let Some(path) = other.strip_prefix("--aiken=") {
                    aiken_bin = Some(path.to_string());
                } else {
                    eprintln!("aiken-lsp-mux: ignoring unknown argument `{other}`");
                }
            }
        }
    }

    let aiken_bin = aiken_bin.unwrap_or_else(|| "aiken".to_string());

    if let Err(err) = mux::run(aiken_bin) {
        eprintln!("aiken-lsp-mux: fatal error: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}
