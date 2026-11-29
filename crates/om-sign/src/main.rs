//! `om-sign keygen <file> | sign <file> | verify <file>`: make the release
//! key pair, sign a release file (key in ODINS_MIRROR_SIGNING_KEY), or check
//! one. Small on purpose, so the signing workflow builds it in seconds.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match om_sign::command(&args) {
        Ok(()) => {
            if let [cmd, file] = args.as_slice() {
                if cmd != "keygen" {
                    println!("{cmd}: {file}: ok");
                }
            }
        }
        Err(e) => {
            eprintln!("om-sign: {e:#}");
            std::process::exit(1);
        }
    }
}
