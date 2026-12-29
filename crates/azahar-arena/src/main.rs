//! PDF-Arena adapter binary implementing `medir/adaptadores/comun.h`.
//!
//! Usage:
//!   azahar-arena FICHERO.pdf LADO_PX PREFIJO PAGINA [PAGINA...]
//!
//! Prints one JSON line per step flushed immediately to stdout:
//!   {"paso":"motor","nombre":"Azahar PDF Reader","version":"0.2.0"}
//!   {"paso":"abrir","s":0.003000,"paginas":1}
//!   {"paso":"pagina","n":1,"s":0.012000,"pt":[612.000,792.000],"px":[773,1000]}
//!
//! Writing the PPM file is intentionally outside the per-page timing measurement.

#![forbid(unsafe_code)]

use std::io::{self, Write};
use std::process::ExitCode;
use std::time::Instant;

use azahar_engine::{write_ppm, Document, ENGINE_NAME, ENGINE_VERSION};

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn emit_line(line: &str) {
    let mut stdout = io::stdout().lock();
    let _ = stdout.write_all(line.as_bytes());
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

fn emit_motor(nombre: &str, version: &str) {
    emit_line(&format!(
        "{{\"paso\":\"motor\",\"nombre\":{},\"version\":{}}}",
        json_escape(nombre),
        json_escape(version)
    ));
}

fn emit_abrir(seconds: f64, paginas: usize) {
    emit_line(&format!(
        "{{\"paso\":\"abrir\",\"s\":{seconds:.6},\"paginas\":{paginas}}}"
    ));
}

fn emit_pagina(n: usize, seconds: f64, wpt: f64, hpt: f64, wpx: u32, hpx: u32) {
    emit_line(&format!(
        "{{\"paso\":\"pagina\",\"n\":{n},\"s\":{seconds:.6},\"pt\":[{wpt:.3},{hpt:.3}],\"px\":[{wpx},{hpx}]}}"
    ));
}

fn emit_error(paso: &str, n: Option<usize>, msg: &str) {
    let line = match n {
        Some(page) => format!(
            "{{\"paso\":{},\"n\":{page},\"error\":{}}}",
            json_escape(paso),
            json_escape(msg)
        ),
        None => format!(
            "{{\"paso\":{},\"error\":{}}}",
            json_escape(paso),
            json_escape(msg)
        ),
    };
    emit_line(&line);
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 5 {
        eprintln!(
            "uso: {} FICHERO.pdf LADO_PX PREFIJO PAGINA [PAGINA...]",
            args.first().map(String::as_str).unwrap_or("azahar-arena")
        );
        return ExitCode::from(2);
    }

    let fichero = &args[1];
    let lado: u32 = match args[2].parse::<u32>() {
        Ok(v) if v >= 1 => v,
        _ => {
            eprintln!("LADO_PX inválido: {}", args[2]);
            return ExitCode::from(2);
        }
    };
    let prefijo = &args[3];

    emit_motor(ENGINE_NAME, ENGINE_VERSION);

    let t_open = Instant::now();
    let doc = match Document::open(fichero) {
        Ok(d) => d,
        Err(e) => {
            emit_error("abrir", None, &e.to_string());
            return ExitCode::from(1);
        }
    };
    let n_pages = doc.page_count();
    emit_abrir(t_open.elapsed().as_secs_f64(), n_pages);

    let mut fallos = 0usize;
    for raw_page in &args[4..] {
        let p: usize = match raw_page.parse() {
            Ok(v) if v >= 1 && v <= n_pages => v,
            _ => {
                let p_num = raw_page.parse::<usize>().ok().filter(|&v| v > 0);
                emit_error("pagina", p_num, "la página no existe");
                fallos += 1;
                continue;
            }
        };

        let t_page = Instant::now();
        let (pix, (wpt, hpt)) = match doc.render_page_fit(p - 1, lado) {
            Ok(res) => res,
            Err(e) => {
                emit_error("pagina", Some(p), &e.to_string());
                fallos += 1;
                continue;
            }
        };
        let elapsed = t_page.elapsed().as_secs_f64();
        emit_pagina(p, elapsed, wpt, hpt, pix.width, pix.height);

        // Save PPM outside timing measurement per PDF-Arena protocol.
        let ppm_path = format!("{prefijo}_p{p}.ppm");
        let rgb = pix.to_rgb_bytes();
        let _ = write_ppm(ppm_path, pix.width, pix.height, &rgb);
    }

    if fallos > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}
