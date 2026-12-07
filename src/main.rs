fn main() {
    std::process::exit(provefix::cli::main(std::env::args_os().skip(1).collect()));
}
