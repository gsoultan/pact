//! Compresses and decompresses files.
//!
//! ```text
//! pact [-l level] [-d] [-T threads] [-o out] file
//! ```

use std::process::exit;

fn usage() -> ! {
    eprintln!("usage: pact [-l level] [-d] [-T threads] [-o out] file");
    exit(2)
}

fn main() {
    let mut opt = pact::Options::default();
    let (mut decompress, mut out, mut input) = (false, None::<String>, None::<String>);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "-d" => decompress = true,
            "-l" => {
                opt.level = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            "-T" => {
                opt.threads = args
                    .next()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            "-o" => out = Some(args.next().unwrap_or_else(|| usage())),
            _ if a.starts_with('-') => usage(),
            _ if input.is_none() => input = Some(a),
            _ => usage(),
        }
    }
    let input = input.unwrap_or_else(|| usage());
    let src = std::fs::read(&input).unwrap_or_else(|e| fail(&e));
    let (res, name) = if decompress {
        let res = pact::decompress(&src, &opt).unwrap_or_else(|e| fail(&e));
        let name = out.unwrap_or_else(|| match input.strip_suffix(".pact") {
            Some(s) => s.to_string(),
            None => format!("{input}.out"),
        });
        (res, name)
    } else {
        (
            pact::compress(&src, &opt),
            out.unwrap_or_else(|| format!("{input}.pact")),
        )
    };
    std::fs::write(&name, &res).unwrap_or_else(|e| fail(&e));
    eprintln!("{name}: {} -> {} bytes", src.len(), res.len());
}

fn fail(e: &dyn std::fmt::Display) -> ! {
    eprintln!("pact: {e}");
    exit(1)
}
