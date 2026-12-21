//! `tandem-shim --socket PATH [options] -- PROGRAM [ARGS...]` (see [`tandem_shim::cli`]).

fn main() -> std::process::ExitCode {
    tandem_shim::cli::main()
}
