//! Compresses and decompresses files.
//!
//! ```text
//! pressa [-l level] [-d] [-T threads] [--logs] [--from old] [-o out] file
//! ```
//!
//! With `--from`, stores only what changed since an older version of the file, which it
//! takes again to get the file back: `pressa --from v1 v2` makes `v2.pressa`, and
//! `pressa -d --from v1 v2.pressa` makes `v2`. Both versions are held in memory.
//!
//! `--logs` is for files with an entry on each line that looks much like others. It makes
//! them a good deal smaller, and slower to decompress, which needs no option.
//!
//! With `-` as the file, reads standard input and streams to standard output
//! (or to `-o out`), holding only one block in memory, as in
//! `tar c dir | pressa - | ssh host 'pressa -d - | tar x'`.

use std::io::{self, Read, Write};
use std::process::exit;

fn usage() -> ! {
    eprintln!("usage: pressa [-l level] [-d] [-T threads] [--logs] [--from old] [-o out] file");
    exit(2)
}

fn main() {
    let mut opt = pressa::Options::default();
    let (mut decompress, mut out, mut input) = (false, None::<String>, None::<String>);
    let mut from = None::<String>;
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
            "--logs" => opt.logs = true,
            "--from" => from = Some(args.next().unwrap_or_else(|| usage())),
            "-o" => out = Some(args.next().unwrap_or_else(|| usage())),
            _ if a.starts_with('-') && a != "-" => usage(),
            _ if input.is_none() => input = Some(a),
            _ => usage(),
        }
    }
    let input = input.unwrap_or_else(|| usage());
    let old = from.map(|name| std::fs::read(&name).unwrap_or_else(|e| fail(&e)));
    if input == "-" {
        if let Some(old) = old {
            between(decompress, opt.level, &old, out.as_deref()).unwrap_or_else(|e| fail(&e));
            return;
        }
        stream(decompress, &opt, out.as_deref()).unwrap_or_else(|e| fail(&e));
        return;
    }
    let src = std::fs::read(&input).unwrap_or_else(|e| fail(&e));
    let (res, name) = if decompress {
        // The library stops at 1 GiB unless told otherwise.
        opt.max_output = usize::MAX;
        let res = match &old {
            Some(old) => apply(old, &src),
            None => pressa::decompress(&src, &opt).unwrap_or_else(|e| fail(&e)),
        };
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
            match &old {
                Some(old) => pressa::patch::make(old, &src, opt.level),
                None => pressa::compress(&src, &opt),
            },
            out.unwrap_or_else(|| format!("{input}.pressa")),
        )
    };
    std::fs::write(&name, &res).unwrap_or_else(|e| fail(&e));
    eprintln!("{name}: {} -> {} bytes", src.len(), res.len());
}

/// What `patch` makes of the old version.
fn apply(old: &[u8], patch: &[u8]) -> Vec<u8> {
    if !pressa::patch::is_patch(patch) && pressa::content_size(patch).is_ok() {
        fail(&"this was not made with --from");
    }
    let mut new = Vec::new();
    let max = usize::MAX;
    let done = pressa::patch::Decoder::new().decode_into(old, patch, &mut new, max);
    done.unwrap_or_else(|e| fail(&e));
    new
}

/// Does the same as [`stream`] with an old version, which takes all the input first.
fn between(decompress: bool, level: u32, old: &[u8], out: Option<&str>) -> io::Result<()> {
    let mut src = Vec::new();
    io::stdin().lock().read_to_end(&mut src)?;
    let res = if decompress {
        apply(old, &src)
    } else {
        pressa::patch::make(old, &src, level)
    };
    match out {
        Some(name) => std::fs::write(name, res),
        None => io::stdout().lock().write_all(&res),
    }
}

/// Streams standard input to `out`, or to standard output.
fn stream(decompress: bool, opt: &pressa::Options, out: Option<&str>) -> io::Result<()> {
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
        let mut e = pressa::stream::Encoder::new(w, opt.level).logs(opt.logs);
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
