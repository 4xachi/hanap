use std::io;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("serve") => {
            if let Err(err) = hanap_core::protocol::run_stdio_worker() {
                eprintln!("hanap-core serve fatal error: {err}");
                std::process::exit(1);
            }
        }
        Some("--version") | Some("-V") => {
            println!("hanap-core {}", env!("CARGO_PKG_VERSION"));
        }
        _ => {
            let _ = io::Write::write_all(
                &mut io::stderr(),
                b"usage: hanap-core serve\n",
            );
            std::process::exit(2);
        }
    }
}
