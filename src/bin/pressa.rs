//! Compresses and decompresses files.
//!
//! ```text
//! pressa [-l level] [-d] [-T threads] [-o out] file
//! ```
//!
//! With `-` as the file, reads standard input and streams to standard output
//! (or to `-o out`), holding only one block in memory, as in
//! `tar c dir | pressa - | ssh host 'pressa -d - | tar x'`.

use std::io::{self, Read, Write};
use std::process::exit;

fn usage() -> ! {
    eprintln!("usage: pressa [-l level] [-d] [-T threads] [-o out] file");
    exit(2)
}

fn main() {
    let mut opt = pressa::Options::default();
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
            _ if a.starts_with('-') && a != "-" => usage(),
            _ if input.is_none() => input = Some(a),
            _ => usage(),
        }
    }
    let input = input.unwrap_or_else(|| usage());
    if input == "-" {
        stream(decompress, opt.level, out.as_deref()).unwrap_or_else(|e| fail(&e));
        return;
    }
    let src = std::fs::read(&input).unwrap_or_else(|e| fail(&e));
    let (res, name) = if decompress {
        // The library stops at 1 GiB unless told otherwise.
        opt.max_output = usize::MAX;
        let res = pressa::decompress(&src, &opt).unwrap_or_else(|e| fail(&e));
        let name = out.unwrap_or_else(|| {
            // `.pact` is what the tool wrote before it was renamed.
            let stem = [".pressa", ".pact"]
                .iter()
                .find_map(|ext| input.strip_suffix(ext));
            stem.map_or_else(|| format!("{input}.out"), str::to_string)
        });
        (res, name)
    } else {
        (
            pressa::compress(&src, &opt),
            out.unwrap_or_else(|| format!("{input}.pressa")),
        )
    };
    std::fs::write(&name, &res).unwrap_or_else(|e| fail(&e));
    eprintln!("{name}: {} -> {} bytes", src.len(), res.len());
}

/// Streams standard input to `out`, or to standard output.
fn stream(decompress: bool, level: u32, out: Option<&str>) -> io::Result<()> {
    let w: Box<dyn Write> = match out {
        Some(name) => Box::new(std::fs::File::create(name)?),
        None => Box::new(io::stdout().lock()),
    };
    let mut w = io::BufWriter::with_capacity(1 << 16, w);
    let r = io::BufReader::with_capacity(1 << 16, io::stdin().lock());
    if decompress {
        io::copy(&mut pressa::stream::Decoder::new(r), &mut w)?;
        w.flush()
    } else {
        let mut e = pressa::stream::Encoder::new(w, level);
        copy_all(r, &mut e)?;
        e.finish()?.flush()
    }
}

/// Copies `r` to `w` in large pieces, so the encoder sees whole blocks.
fn copy_all(mut r: impl Read, w: &mut impl Write) -> io::Result<()> {
    let mut buf = vec![0u8; 1 << 20];
    loop {
        match r.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => w.write_all(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn fail(e: &dyn std::fmt::Display) -> ! {
    eprintln!("pressa: {e}");
    exit(1)
}
