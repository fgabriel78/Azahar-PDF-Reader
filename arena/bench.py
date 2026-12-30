#!/usr/bin/env python3
"""Cross-platform (Windows/macOS/Linux) benchmark harness for Azahar PDF Reader against PDF-Arena corpora.

Does NOT modify anything inside the pdf-arena repository; imports its scoring logic read-only
and executes `azahar-arena` using `subprocess.run` with timeouts.

Usage:
  python arena/bench.py conforme [--limit N] [--filter SUBSTR]
  python arena/bench.py hostil [--limit N] [--filter SUBSTR]
  python arena/bench.py corrientes [--limit N] [--workers N] [--no-detalle]
  python arena/bench.py monstruos [--names fractal babel ...]
  python arena/bench.py reales [--limit N] [--filter SUBSTR] [--build-refs] [--no-detalle]
  python arena/bench.py sorpresa [--semilla N] [--limit N] [--filter SUBSTR] [--build-refs] [--no-detalle]
"""
import argparse
import collections
import json
import os
import subprocess
import sys
import tempfile
import time

import numpy as np

from concurrent.futures import ThreadPoolExecutor

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ARENA_ROOT = r"C:\Users\fgabr\Dev\pdf-arena"
DEFAULT_BIN = os.path.join(REPO_ROOT, "target", "release", "azahar-arena.exe")
if not os.path.exists(DEFAULT_BIN):
    DEFAULT_BIN = os.path.join(REPO_ROOT, "target", "release", "azahar-arena")

sys.path.insert(0, ARENA_ROOT)
sys.path.insert(0, os.path.join(ARENA_ROOT, "medir"))

UMBRAL_CONFORME = 16.0
UMBRAL_JBIG2 = 0.01
# Matches medir/paginas_corrientes.py SIN_DETALLE
CORRIENTES_SIN_DETALLE = {"bits", "trama"}

WIN_CRASH_CODES = {
    0xC0000005,  # ACCESS_VIOLATION
    0xC00000FD,  # STACK_OVERFLOW
    0xC000001D,  # ILLEGAL_INSTRUCTION
    0xC0000094,  # INTEGER_DIVIDE_BY_ZERO
    0xC0000409,  # STACK_BUFFER_OVERRUN
    0xC0000374,  # HEAP_CORRUPTION
}


def leer_ppm(ruta):
    with open(ruta, "rb") as f:
        data = f.read()
    # Skip header: P6, optional comments, W H, 255
    pos = 0
    tokens = []
    while len(tokens) < 4:
        while pos < len(data) and data[pos] in b" \t\r\n":
            pos += 1
        if pos < len(data) and data[pos] == ord("#"):
            while pos < len(data) and data[pos] not in b"\r\n":
                pos += 1
            continue
        start = pos
        while pos < len(data) and data[pos] not in b" \t\r\n#":
            pos += 1
        tokens.append(data[start:pos])
    assert tokens[0] == b"P6", f"invalid PPM magic: {tokens[0]}"
    w, h = int(tokens[1]), int(tokens[2])
    pos += 1  # single whitespace byte after maxval
    raw = data[pos : pos + w * h * 3]
    if len(raw) != w * h * 3:
        raise ValueError(f"truncated PPM: expected {w*h*3}, got {len(raw)}")
    return np.frombuffer(raw, dtype=np.uint8).reshape((h, w, 3))


def is_crash_returncode(rc):
    if rc < 0:
        return True
    if rc == 101:  # Rust panic exit code
        return True
    if (rc & 0xFFFFFFFF) in WIN_CRASH_CODES:
        return True
    return False


def run_adapter(exe, pdf, lado, prefix, pages, timeout):
    cmd = [exe, pdf, str(lado), prefix] + [str(p) for p in pages]
    t0 = time.perf_counter()
    try:
        proc = subprocess.run(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=timeout,
        )
        elapsed = time.perf_counter() - t0
        return proc.returncode, proc.stdout.decode("utf-8", "replace"), proc.stderr.decode("utf-8", "replace"), elapsed, False
    except subprocess.TimeoutExpired:
        elapsed = time.perf_counter() - t0
        return None, "", "timeout", elapsed, True


def cmd_conforme(args):
    import conforme
    import conformidad

    corpus = os.path.join(ARENA_ROOT, "out", "conforme")
    pruebas, semilla = conformidad.importar_pruebas(corpus)
    items = list(pruebas.items())
    if args.filter:
        items = [(k, v) for k, v in items if args.filter in k or args.filter in v[0]]
    if args.limit:
        items = items[: args.limit]

    ok = 0
    by_cat = collections.defaultdict(lambda: [0, 0])
    failures = []

    with tempfile.TemporaryDirectory(prefix="azahar_conf_") as tmp:
        for name, (cat, desc, objetivo, _fn) in items:
            pdf = os.path.join(corpus, f"{name}.pdf")
            if not os.path.exists(pdf):
                failures.append((name, cat, "missing_pdf", desc))
                by_cat[cat][1] += 1
                continue
            prefix = os.path.join(tmp, name)
            lado = 800 if cat == "JBIG2" else 200
            rc, _out, err, _dt, timed_out = run_adapter(args.bin, pdf, lado, prefix, [1], args.timeout)
            ppm = prefix + "_p1.ppm"
            by_cat[cat][1] += 1

            if timed_out:
                failures.append((name, cat, "cuelgue", desc))
                continue
            if is_crash_returncode(rc):
                failures.append((name, cat, f"cierre(rc={rc})", err.strip()[:100]))
                continue
            if not os.path.exists(ppm):
                failures.append((name, cat, "sin_salida", err.strip()[:100]))
                continue
            try:
                img = leer_ppm(ppm)
            except Exception as e:
                failures.append((name, cat, "ppm_error", str(e)))
                continue

            if cat == "JBIG2":
                try:
                    cas = conformidad.casillas_jbig2(name, semilla, img)
                    worst = max(d for _, d in cas)
                    good = sum(1 for _, d in cas if d <= UMBRAL_JBIG2)
                    if good == len(cas):
                        ok += 1
                        by_cat[cat][0] += 1
                    else:
                        failures.append((name, cat, f"mal({good}/{len(cas)} worst={worst:.3f})", desc))
                except Exception as e:
                    failures.append((name, cat, "jbig2_eval_err", str(e)))
            else:
                mean_rgb = conformidad.color_centro(img)
                diff = float(np.abs(mean_rgb - np.array(objetivo)).mean())
                if diff <= UMBRAL_CONFORME:
                    ok += 1
                    by_cat[cat][0] += 1
                else:
                    got = tuple(int(round(x)) for x in mean_rgb)
                    failures.append((name, cat, f"mal(got={got} exp={objetivo} dif={diff:.1f})", desc))

    print(f"CONFORMIDAD: {ok}/{len(items)} ({100.0 * ok / max(1, len(items)):.1f}%)")
    print("Por categoría:")
    for cat in sorted(by_cat):
        g, t = by_cat[cat]
        print(f"  {cat:16s} {g:3d}/{t:<3d}")
    if failures:
        print(f"\nFallos ({len(failures)}):")
        for name, cat, status, detail in failures:
            print(f"  [{cat:13s}] {name:26s} {status:42s} {detail[:70]}")


def cmd_hostil(args):
    import hostil

    corpus = os.path.join(ARENA_ROOT, "out", "hostil")
    cases = list(hostil.CASOS.keys())
    if args.filter:
        cases = [c for c in cases if args.filter in c]
    if args.limit:
        cases = cases[: args.limit]

    aguanta = 0
    cierres = []
    cuelgues = []

    with tempfile.TemporaryDirectory(prefix="azahar_hostil_") as tmp:
        for name in cases:
            pdf = os.path.join(corpus, f"{name}.pdf")
            if not os.path.exists(pdf):
                continue
            prefix = os.path.join(tmp, name)
            rc, _out, err, dt, timed_out = run_adapter(args.bin, pdf, 200, prefix, [1], args.timeout)
            if timed_out:
                cuelgues.append((name, dt))
            elif is_crash_returncode(rc):
                cierres.append((name, rc, err.strip()[:120]))
            else:
                aguanta += 1

    total = len(cases)
    print(f"ESTABILIDAD: {aguanta}/{total} aguanta | {len(cierres)} cierre | {len(cuelgues)} cuelgue")
    for name, rc, err in cierres:
        print(f"  CIERRE   {name:28s} rc={rc:#x} {err}")
    for name, dt in cuelgues:
        print(f"  CUELGUE  {name:28s} >{args.timeout}s")


def cmd_corrientes(args):
    import corrientes
    import fino

    corpus = os.path.join(ARENA_ROOT, "out", "corrientes")
    with open(os.path.join(corpus, "indice.json"), encoding="utf-8") as f:
        indice = json.load(f)
    lado = indice["lado"]
    paginas = list(enumerate(indice["paginas"]))
    if args.limit:
        paginas = paginas[: args.limit]

    def run_one(item):
        idx, entry = item
        tipos = entry.get("tipos", [])
        umbral = entry.get("umbral", 0.025)
        timeout = entry.get("limite", args.timeout)

        pdf = os.path.join(corpus, f"p{idx:02d}.pdf")
        ref_path = os.path.join(corpus, f"p{idx:02d}.ppm")
        with tempfile.TemporaryDirectory(prefix=f"azahar_corr_{idx}_") as tmp:
            prefix = os.path.join(tmp, f"c{idx}")
            rc, _out, _err, _dt, timed_out = run_adapter(args.bin, pdf, lado, prefix, [1], timeout)
            ppm = prefix + "_p1.ppm"

            if timed_out or is_crash_returncode(rc) or not os.path.exists(ppm):
                status = "cuelgue" if timed_out else ("cierre" if is_crash_returncode(rc) else "error")
                return idx, status, 100.0, tipos

            suyo = leer_ppm(ppm)
            ref = leer_ppm(ref_path)
            if suyo.shape != ref.shape:
                return idx, f"shape({suyo.shape}!={ref.shape})", 100.0, tipos

            d = corrientes.distintos(suyo, ref)
            if d <= umbral:
                if not args.no_detalle and not (CORRIENTES_SIN_DETALLE & set(tipos)):
                    if not fino.se_parecen(fino.gris(suyo), fino.gris(ref)):
                        return idx, "detalle", round(100.0 * d, 2), tipos
                return idx, "bien", round(100.0 * d, 2), tipos

            if corrientes.bloques(suyo).std((0, 1)).max() < 1:
                return idx, "blanco", round(100.0 * d, 2), tipos
            return idx, "mal", round(100.0 * d, 2), tipos

    t0 = time.perf_counter()
    if args.workers <= 1:
        results = [run_one(item) for item in paginas]
    else:
        with ThreadPoolExecutor(max_workers=args.workers) as ex:
            results = list(ex.map(run_one, paginas))
    elapsed = time.perf_counter() - t0

    counts = collections.Counter()
    fail_by_tipo = collections.Counter()
    total_by_tipo = collections.Counter()
    failures = []

    for idx, status, pct, tipos in results:
        for t in tipos:
            total_by_tipo[t] += 1
        bucket = status if status in ("bien", "detalle", "mal", "blanco", "error", "cierre", "cuelgue") else "mal"
        counts[bucket] += 1
        if bucket != "bien":
            for t in tipos:
                fail_by_tipo[t] += 1
            failures.append((idx, status, pct, tipos))

    ok = counts["bien"]
    total = len(paginas)
    sem = indice.get("semilla", "?")
    print(
        f"CORRIENTES (semilla={sem}, lado={lado}): {ok}/{total} ({100.0 * ok / max(1, total):.1f}%) "
        f"| bien {ok}  detalle {counts['detalle']}  mal {counts['mal']}  blanco {counts['blanco']}  "
        f"error {counts['error']}  cierre {counts['cierre']}  cuelgue {counts['cuelgue']} "
        f"| total={elapsed:.1f}s"
    )
    if fail_by_tipo:
        print("Fallos por tipo de elemento (peor primero):")
        for tipo, cnt in fail_by_tipo.most_common():
            tot = total_by_tipo[tipo]
            print(f"  {tipo:28s} {cnt:3d}/{tot:<3d} fallos ({100.0*cnt/tot:.0f}%)")
    if args.show_failures and failures:
        print(f"\nPrimeros fallos ({min(args.show_failures, len(failures))}/{len(failures)}):")
        for idx, st, pct, tipos in failures[: args.show_failures]:
            print(f"  p{idx:03d} {st:10s} {pct:6.2f}%  {', '.join(tipos)}")


def cmd_monstruos(args):
    out_dir = os.path.join(ARENA_ROOT, "out")
    names = args.names or [
        "fractal",
        "babel",
        "guiones",
        "ovillo",
        "cebolla",
        "oraculo",
        "firmamento",
        "enigma",
        "pergamino",
        "malla",
    ]
    print(f"{'MONSTRUO':14s} {'ESTADO':10s} {'ABRIR_S':>9s} {'PAG_S':>9s} {'PX':>12s} DETALLE")
    with tempfile.TemporaryDirectory(prefix="azahar_mon_") as tmp:
        for name in names:
            pdf = os.path.join(out_dir, f"singularidad_{name}.pdf")
            if not os.path.exists(pdf):
                print(f"{name:14s} {'missing':10s}")
                continue
            prefix = os.path.join(tmp, name)
            rc, out, err, dt, timed_out = run_adapter(args.bin, pdf, args.lado, prefix, [1], args.timeout)
            if timed_out:
                print(f"{name:14s} {'cuelgue':10s} {'-':>9s} {f'>{args.timeout}s':>9s} {'-':>12s}")
                continue
            if is_crash_returncode(rc):
                print(f"{name:14s} {'cierre':10s} {'-':>9s} {dt:8.3f}s {'-':>12s} rc={rc}")
                continue
            abrir_s = "-"
            pag_s = "-"
            px = "-"
            detail = ""
            estado = "error"
            for line in out.splitlines():
                try:
                    ev = json.loads(line)
                except Exception:
                    continue
                if ev.get("paso") == "abrir":
                    if "error" in ev:
                        detail = ev["error"]
                    else:
                        abrir_s = f"{ev['s']:.4f}s"
                elif ev.get("paso") == "pagina":
                    if "error" in ev:
                        detail = ev["error"]
                    else:
                        pag_s = f"{ev['s']:.4f}s"
                        px = f"{ev['px'][0]}x{ev['px'][1]}"
                        estado = "ok"
            print(f"{name:14s} {estado:10s} {abrir_s:>9s} {pag_s:>9s} {px:>12s} {detail[:50]}")


REALES_LADO = 800
REALES_BLOQUE = 8
REALES_NIVELES = 32
REALES_UMBRAL = 0.01
REALES_TINTA = 0.6


def to_blocks(img):
    h, w = img.shape[0] // REALES_BLOQUE, img.shape[1] // REALES_BLOQUE
    if h == 0 or w == 0:
        return None
    return (
        img[: h * REALES_BLOQUE, : w * REALES_BLOQUE]
        .reshape(h, REALES_BLOQUE, w, REALES_BLOQUE, 3)
        .mean((1, 3))
        .round()
        .astype(np.uint8)
    )


def reales_distintos(a, b):
    if abs(a.shape[0] - b.shape[0]) > 1 or abs(a.shape[1] - b.shape[1]) > 1:
        return 1.0
    h, w = min(a.shape[0], b.shape[0]), min(a.shape[1], b.shape[1])
    return float((np.abs(a[:h, :w].astype(int) - b[:h, :w]).max(2) > REALES_NIVELES).mean())


def reales_tinta(a, b):
    h, w = min(a.shape[0], b.shape[0]), min(a.shape[1], b.shape[1])
    colores, veces = np.unique(b.reshape(-1, 3).astype(int) @ (65536, 256, 1), return_counts=True)
    fondo = int(colores[veces.argmax()])
    fondo = np.array((fondo >> 16, fondo >> 8 & 255, fondo & 255))

    def suave(x):
        p = np.pad(x[:h, :w].astype(int) - fondo, ((1, 1), (1, 1), (0, 0)), "edge")
        return sum(p[i : i + h, j : j + w] for i in range(3) for j in range(3))

    sa, sb = suave(a), suave(b)
    todo = max(np.abs(sa).sum(), np.abs(sb).sum())
    return float(np.abs(sa - sb).sum() / todo) if todo else 0.0


def reales_liso(b):
    return int(np.ptp(b.astype(int), axis=(0, 1)).max()) <= 2


def reales_coinciden(a, b):
    return reales_distintos(a, b) <= REALES_UMBRAL and reales_tinta(a, b) <= REALES_TINTA


def render_judge_mupdf_rgb(pdf_path, page_num=1):
    import pymupdf

    doc = pymupdf.open(pdf_path)
    try:
        if page_num < 1 or page_num > len(doc):
            return None
        page = doc[page_num - 1]
        r = page.rect
        denom = max(float(r.width), float(r.height), 1e-6)
        scale = REALES_LADO / denom
        pix = page.get_pixmap(matrix=pymupdf.Matrix(scale, scale), colorspace=pymupdf.csRGB, alpha=False)
        return np.frombuffer(pix.samples, dtype=np.uint8).reshape(pix.height, pix.width, 3).copy()
    finally:
        doc.close()


def render_judge_pdfium_rgb(pdf_path, page_num=1):
    import pypdfium2 as pdfium

    doc = pdfium.PdfDocument(pdf_path)
    try:
        if page_num < 1 or page_num > len(doc):
            return None
        page = doc[page_num - 1]
        w, h = page.get_size()
        denom = max(float(w), float(h), 1e-6)
        scale = REALES_LADO / denom
        bm = page.render(scale=scale)
        arr = bm.to_numpy()
        if arr.ndim == 3 and arr.shape[2] >= 3:
            return arr[:, :, [2, 1, 0]].copy()  # BGR/BGRX -> RGB
        return None
    finally:
        doc.close()


def build_reales_refs(names, detalle_names, pdf_dir, bloques_dir, force=False, need_gris=True):
    import fino

    os.makedirs(bloques_dir, exist_ok=True)
    judges = []
    for jname, mod_name, fn in (
        ("mupdf", "pymupdf", render_judge_mupdf_rgb),
        ("pdfium", "pypdfium2", render_judge_pdfium_rgb),
    ):
        try:
            __import__(mod_name)
        except ImportError:
            continue
        npz_path = os.path.join(bloques_dir, f"ref_{jname}.npz")
        gris_path = os.path.join(bloques_dir, f"ref_gris_{jname}.npz")
        build_blk = force or not os.path.exists(npz_path)
        build_gr = need_gris and (force or not os.path.exists(gris_path))
        if build_blk or build_gr:
            what = "blocks+gris" if (build_blk and build_gr) else ("blocks" if build_blk else "gris")
            target_names = names if build_blk else [n for n in names if n in detalle_names]
            print(f"Building {what} reference cache for {jname} ({len(target_names)} PDFs)...", flush=True)
            t0 = time.perf_counter()
            out_blk = {}
            out_gris = {}
            errs = 0
            for n in target_names:
                p = os.path.join(pdf_dir, f"{n}.pdf")
                if not os.path.exists(p):
                    continue
                try:
                    rgb = fn(p, 1)
                    if rgb is None:
                        continue
                    if build_blk:
                        blk = to_blocks(rgb)
                        if blk is not None:
                            out_blk[n] = blk
                    if build_gr and n in detalle_names:
                        out_gris[n] = fino.gris(rgb)
                except Exception:
                    errs += 1
            if build_blk:
                np.savez_compressed(npz_path, **out_blk)
            if build_gr:
                np.savez_compressed(gris_path, **out_gris)
            print(
                f"  Saved {jname} ({len(out_blk)} blk, {len(out_gris)} gris, {errs} errs) in {time.perf_counter() - t0:.1f}s",
                flush=True,
            )
        judges.append(jname)
    return judges


def cmd_reales(args):
    import fino

    corpus_json = os.path.join(ARENA_ROOT, "medir", "reales_corpus.json")
    pdf_dir = os.path.join(ARENA_ROOT, "out", "reales", "pdfjs", "test", "pdfs")
    bloques_dir = os.path.join(ARENA_ROOT, "out", "reales", "bloques")

    with open(corpus_json, encoding="utf-8") as f:
        corpus = json.load(f)["paginas"]

    all_names = sorted(corpus)
    detalle_names = {n for n, info in corpus.items() if info.get("detalle", False)}
    need_gris = not args.no_detalle

    missing_blk = not (
        os.path.exists(os.path.join(bloques_dir, "ref_mupdf.npz"))
        or os.path.exists(os.path.join(bloques_dir, "ref_pdfium.npz"))
    )
    missing_gris = need_gris and not (
        os.path.exists(os.path.join(bloques_dir, "ref_gris_mupdf.npz"))
        and os.path.exists(os.path.join(bloques_dir, "ref_gris_pdfium.npz"))
    )
    if args.build_refs or missing_blk or missing_gris:
        build_reales_refs(all_names, detalle_names, pdf_dir, bloques_dir, force=args.build_refs, need_gris=need_gris)

    judge_data = {}
    gris_data = {}
    for jname in ("mupdf", "pdfium"):
        npz_path = os.path.join(bloques_dir, f"ref_{jname}.npz")
        if os.path.exists(npz_path):
            judge_data[jname] = dict(np.load(npz_path))
        if need_gris:
            gris_path = os.path.join(bloques_dir, f"ref_gris_{jname}.npz")
            if os.path.exists(gris_path):
                gris_data[jname] = dict(np.load(gris_path))
    if not judge_data:
        raise SystemExit("No reference caches found. Install pypdfium2 or pymupdf and run with --build-refs.")

    names = list(all_names)
    if args.filter:
        names = [n for n in names if args.filter.lower() in n.lower()]
    if args.limit:
        names = names[: args.limit]

    def run_one(name):
        pdf = os.path.join(pdf_dir, f"{name}.pdf")
        if not os.path.exists(pdf):
            return name, "error", 0.0, "missing_pdf", None, None, None
        with tempfile.TemporaryDirectory(prefix="azahar_real_") as tmp:
            prefix = os.path.join(tmp, "r")
            rc, out, err, dt, timed_out = run_adapter(args.bin, pdf, REALES_LADO, prefix, [1], args.timeout)
            err_msg = ""
            render_s = dt
            for line in out.splitlines():
                try:
                    ev = json.loads(line)
                except Exception:
                    continue
                if "error" in ev and not err_msg:
                    err_msg = str(ev["error"])
                if ev.get("paso") == "pagina" and "s" in ev:
                    render_s = float(ev["s"])
            if not err_msg and err:
                err_msg = err.strip()[:160]

            if timed_out:
                return name, "cuelgue", render_s, f">{args.timeout}s", None, None, None
            if is_crash_returncode(rc):
                return name, "cierre", render_s, f"rc={rc:#x} {err_msg}", None, None, None
            ppm = prefix + "_p1.ppm"
            if not os.path.exists(ppm):
                return name, "error", render_s, err_msg or "sin_salida", None, None, None
            try:
                img = leer_ppm(ppm)
                blocks = to_blocks(img)
            except Exception as e:
                return name, "error", render_s, f"ppm_error: {e}", None, None, None
            if blocks is None:
                return name, "error", render_s, "empty_blocks", None, None, None

        # Choose reference judges that match entry["jueces"], falling back to all loaded judges.
        entry_judges = [j for j in corpus[name].get("jueces", []) if j in judge_data and name in judge_data[j]]
        if not entry_judges:
            entry_judges = [j for j in judge_data if name in judge_data[j]]
        if not entry_judges:
            return name, "skip", render_s, "no_ref", None, None, None

        best_d = 1.0
        best_t = 1.0
        best_reason = None
        matched_judges = []
        for j in entry_judges:
            ref = judge_data[j][name]
            d = reales_distintos(blocks, ref)
            t = reales_tinta(blocks, ref)
            if d <= REALES_UMBRAL and t <= REALES_TINTA:
                matched_judges.append((j, d, t))
            if d < best_d or (d == best_d and t < best_t):
                best_d, best_t = d, t
                if abs(blocks.shape[0] - ref.shape[0]) > 1 or abs(blocks.shape[1] - ref.shape[1]) > 1:
                    best_reason = f"size_mismatch({blocks.shape[:2]}!={ref.shape[:2]})"
                elif d > REALES_UMBRAL:
                    best_reason = "diff>1%"
                else:
                    best_reason = "tinta>60%"

        if matched_judges:
            j0, d0, t0_val = matched_judges[0]
            if need_gris and name in detalle_names:
                gris_judges = [j for j, _, _ in matched_judges if j in gris_data and name in gris_data[j]]
                if gris_judges:
                    img_gris = fino.gris(img)
                    if not any(fino.se_parecen(img_gris, gris_data[j][name]) for j in gris_judges):
                        return name, "detalle", render_s, "fino", d0, t0_val, gris_judges
            return name, "bien", render_s, "", d0, t0_val, None

        first_ref = judge_data[entry_judges[0]][name]
        if reales_liso(blocks) and not reales_liso(first_ref):
            return name, "blanco", render_s, best_reason or "blank", best_d, best_t, entry_judges
        return name, "mal", render_s, best_reason or "mal", best_d, best_t, entry_judges

    t0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=args.workers) as ex:
        results = list(ex.map(run_one, names))
    elapsed = time.perf_counter() - t0

    counts = collections.Counter()
    error_msgs = collections.Counter()
    mal_reasons = collections.Counter()
    render_times = []
    failures = []
    report_items = []

    for name, status, render_s, detail, d, t, refs_used in results:
        if status == "skip":
            continue
        counts[status] += 1
        if status in ("bien", "detalle", "mal", "blanco"):
            render_times.append(render_s)
        if status == "error":
            error_msgs[detail[:80]] += 1
        elif status == "mal":
            mal_reasons[(detail.split("(")[0] if detail else "mal")] += 1
        if status != "bien":
            failures.append((name, status, detail, d, t))
        report_items.append(
            {
                "name": name,
                "status": status,
                "s": round(render_s, 4),
                "detail": detail,
                "distintos": round(d, 4) if d is not None else None,
                "tinta": round(t, 4) if t is not None else None,
                "refs": refs_used,
            }
        )

    judged = sum(counts.values())
    bien = counts["bien"]
    med_s = sorted(render_times)[len(render_times) // 2] if render_times else 0.0
    print(
        f"REALES (pdf.js): {bien}/{judged} ({100.0 * bien / max(1, judged):.1f}%) "
        f"| bien {bien}  detalle {counts['detalle']}  mal {counts['mal']}  blanco {counts['blanco']}  "
        f"error {counts['error']}  cierre {counts['cierre']}  cuelgue {counts['cuelgue']} "
        f"| mediana={med_s:.3f}s | total={elapsed:.1f}s | jueces={','.join(sorted(judge_data))}"
    )

    if error_msgs:
        print("\nErrores agrupados:")
        for msg, cnt in error_msgs.most_common(15):
            print(f"  {cnt:4d}  {msg}")
    if mal_reasons:
        print("\nMotivos de 'mal':")
        for rsn, cnt in mal_reasons.most_common(10):
            print(f"  {cnt:4d}  {rsn}")
    if args.show_failures and failures:
        print(f"\nPrimeros fallos ({min(args.show_failures, len(failures))}/{len(failures)}):")
        for name, st, detail, d, t in failures[: args.show_failures]:
            ds = f"{100.0 * d:5.1f}%" if d is not None else "    -"
            ts = f"{100.0 * t:5.1f}%" if t is not None else "    -"
            print(f"  {st:7s} d={ds} t={ts}  {name:42s} {detail[:60]}")

    if args.save_report:
        os.makedirs(os.path.dirname(os.path.abspath(args.save_report)), exist_ok=True)
        with open(args.save_report, "w", encoding="utf-8") as f:
            json.dump(
                {
                    "judged": judged,
                    "counts": dict(counts),
                    "median_s": round(med_s, 4),
                    "judges": sorted(judge_data),
                    "items": report_items,
                },
                f,
                indent=2,
            )
        print(f"\nReport saved to {args.save_report}")


def build_sorpresa_refs(plan, pdf_dir, cache_dir, force=False, need_gris=True):
    import fino

    os.makedirs(cache_dir, exist_ok=True)
    judges = []
    for jname, mod_name, fn in (
        ("mupdf", "pymupdf", render_judge_mupdf_rgb),
        ("pdfium", "pypdfium2", render_judge_pdfium_rgb),
    ):
        try:
            __import__(mod_name)
        except ImportError:
            continue
        npz_path = os.path.join(cache_dir, f"ref_{jname}.npz")
        gris_path = os.path.join(cache_dir, f"ref_gris_{jname}.npz")
        build_blk = force or not os.path.exists(npz_path)
        build_gr = need_gris and (force or not os.path.exists(gris_path))
        if build_blk or build_gr:
            total_pages = sum(len(ks) for ks in plan.values())
            print(f"Building sorpresa cache for {jname} ({len(plan)} PDFs, {total_pages} pages)...", flush=True)
            t0 = time.perf_counter()
            out_blk = {}
            out_gris = {}
            errs = 0
            for doc_id, pages in plan.items():
                p = os.path.join(pdf_dir, f"{doc_id}.pdf")
                if not os.path.exists(p):
                    continue
                for k in pages:
                    key = f"{doc_id}|{k}"
                    try:
                        rgb = fn(p, k)
                        if rgb is None:
                            continue
                        if build_blk:
                            blk = to_blocks(rgb)
                            if blk is not None:
                                out_blk[key] = blk
                        if build_gr:
                            out_gris[key] = fino.gris(rgb)
                    except Exception:
                        errs += 1
            if build_blk:
                np.savez_compressed(npz_path, **out_blk)
            if build_gr:
                np.savez_compressed(gris_path, **out_gris)
            print(
                f"  Saved {jname} ({len(out_blk)} blk, {len(out_gris)} gris, {errs} errs) in {time.perf_counter() - t0:.1f}s",
                flush=True,
            )
        judges.append(jname)
    return judges


def cmd_sorpresa(args):
    import fino

    public_dir = os.path.join(ARENA_ROOT, "medir", "sorpresas")
    semilla = args.semilla
    if semilla is None:
        avail = sorted(
            int(fn[:-5]) for fn in os.listdir(public_dir) if fn.endswith(".json") and fn[:-5].isdigit()
        )
        if not avail:
            raise SystemExit(f"No sorpresa seed files found in {public_dir}")
        semilla = avail[-1]

    seed_json = os.path.join(public_dir, f"{semilla}.json")
    pdf_dir = os.path.join(ARENA_ROOT, "out", "sorpresa", str(semilla), "pdf")
    cache_dir = os.path.join(ARENA_ROOT, "out", "sorpresa", str(semilla), "bloques_bench")

    if not os.path.exists(seed_json):
        raise SystemExit(f"Missing sorpresa seed list: {seed_json}")
    if not os.path.isdir(pdf_dir):
        raise SystemExit(f"Missing sorpresa PDFs directory: {pdf_dir}")

    with open(seed_json, encoding="utf-8") as f:
        meta = json.load(f)

    full_plan = {entry["id"]: entry["paginas"] for entry in meta["pdfs"]}
    need_gris = not args.no_detalle

    missing_blk = not (
        os.path.exists(os.path.join(cache_dir, "ref_mupdf.npz"))
        and os.path.exists(os.path.join(cache_dir, "ref_pdfium.npz"))
    )
    missing_gris = need_gris and not (
        os.path.exists(os.path.join(cache_dir, "ref_gris_mupdf.npz"))
        and os.path.exists(os.path.join(cache_dir, "ref_gris_pdfium.npz"))
    )
    if args.build_refs or missing_blk or missing_gris:
        build_sorpresa_refs(full_plan, pdf_dir, cache_dir, force=args.build_refs, need_gris=need_gris)

    judge_data = {}
    gris_data = {}
    for jname in ("mupdf", "pdfium"):
        npz_path = os.path.join(cache_dir, f"ref_{jname}.npz")
        if os.path.exists(npz_path):
            judge_data[jname] = dict(np.load(npz_path))
        if need_gris:
            gris_path = os.path.join(cache_dir, f"ref_gris_{jname}.npz")
            if os.path.exists(gris_path):
                gris_data[jname] = dict(np.load(gris_path))
    if not judge_data:
        raise SystemExit("No sorpresa reference caches found.")

    jnames = sorted(judge_data)

    # Compute unanimity across available local judges (and detalle consensus) once and cache it.
    consensus_path = os.path.join(cache_dir, "consensus.json")
    if args.build_refs or not os.path.exists(consensus_path):
        all_keys = [f"{doc_id}|{k}" for doc_id, pages in full_plan.items() for k in pages]
        unan = []
        for q in all_keys:
            if not all(q in judge_data[j] for j in jnames):
                continue
            if len(jnames) < 2 or all(
                reales_coinciden(judge_data[a][q], judge_data[b][q])
                for i, a in enumerate(jnames)
                for b in jnames[i + 1 :]
            ):
                unan.append(q)
        det_set = []
        if need_gris and all(j in gris_data for j in jnames):
            def check_det(q):
                if not all(q in gris_data[j] for j in jnames):
                    return False
                if len(jnames) < 2:
                    return True
                return all(
                    fino.se_parecen(gris_data[a][q], gris_data[b][q])
                    for i, a in enumerate(jnames)
                    for b in jnames[i + 1 :]
                )

            with ThreadPoolExecutor(max_workers=6) as ex:
                det_set = [q for q, ok in zip(unan, ex.map(check_det, unan)) if ok]
        with open(consensus_path, "w", encoding="utf-8") as f:
            json.dump({"judges": jnames, "unanimes": unan, "detalle": det_set}, f)
        print(f"Sorpresa consensus ({','.join(jnames)}): {len(unan)} pages judged, {len(det_set)} with detalle", flush=True)

    with open(consensus_path, encoding="utf-8") as f:
        cons = json.load(f)
    unan_set = set(cons["unanimes"])
    det_set = set(cons["detalle"]) if need_gris else set()

    doc_ids = sorted(full_plan)
    if args.filter:
        doc_ids = [d for d in doc_ids if args.filter.lower() in d.lower()]
    if args.limit:
        doc_ids = doc_ids[: args.limit]

    # Only run docs that have at least one judged page.
    doc_plan = [
        (doc_id, [k for k in full_plan[doc_id] if f"{doc_id}|{k}" in unan_set])
        for doc_id in doc_ids
    ]
    doc_plan = [(d, ks) for d, ks in doc_plan if ks]

    def run_doc(item):
        doc_id, pages = item
        pdf = os.path.join(pdf_dir, f"{doc_id}.pdf")
        out_rows = []
        if not os.path.exists(pdf):
            for k in pages:
                out_rows.append((f"{doc_id}|{k}", "error", 0.0, "missing_pdf", None, None))
            return out_rows

        with tempfile.TemporaryDirectory(prefix="azahar_sorp_") as tmp:
            prefix = os.path.join(tmp, "s")
            rc, out, err, dt, timed_out = run_adapter(args.bin, pdf, REALES_LADO, prefix, pages, args.timeout)
            page_times = {}
            page_errs = {}
            open_err = ""
            for line in out.splitlines():
                try:
                    ev = json.loads(line)
                except Exception:
                    continue
                if ev.get("paso") == "abrir" and "error" in ev:
                    open_err = str(ev["error"])
                elif ev.get("paso") == "pagina":
                    n = ev.get("n")
                    if "s" in ev:
                        page_times[n] = float(ev["s"])
                    if "error" in ev:
                        page_errs[n] = str(ev["error"])
            if not open_err and err:
                open_err = err.strip()[:160]

            for k in pages:
                key = f"{doc_id}|{k}"
                s_val = page_times.get(k, dt / max(1, len(pages)))
                if timed_out:
                    out_rows.append((key, "cuelgue", s_val, f">{args.timeout}s", None, None))
                    continue
                if is_crash_returncode(rc):
                    out_rows.append((key, "cierre", s_val, f"rc={rc:#x} {open_err}", None, None))
                    continue
                ppm = f"{prefix}_p{k}.ppm"
                if not os.path.exists(ppm):
                    out_rows.append((key, "error", s_val, page_errs.get(k) or open_err or "sin_salida", None, None))
                    continue
                try:
                    img = leer_ppm(ppm)
                    blocks = to_blocks(img)
                except Exception as e:
                    out_rows.append((key, "error", s_val, f"ppm_error: {e}", None, None))
                    continue
                if blocks is None:
                    out_rows.append((key, "error", s_val, "empty_blocks", None, None))
                    continue

                best_d, best_t, best_reason = 1.0, 1.0, None
                matched = []
                for j in jnames:
                    ref = judge_data[j][key]
                    d = reales_distintos(blocks, ref)
                    t = reales_tinta(blocks, ref)
                    if d <= REALES_UMBRAL and t <= REALES_TINTA:
                        matched.append((j, d, t))
                    if d < best_d or (d == best_d and t < best_t):
                        best_d, best_t = d, t
                        if abs(blocks.shape[0] - ref.shape[0]) > 1 or abs(blocks.shape[1] - ref.shape[1]) > 1:
                            best_reason = f"size_mismatch({blocks.shape[:2]}!={ref.shape[:2]})"
                        elif d > REALES_UMBRAL:
                            best_reason = "diff>1%"
                        else:
                            best_reason = "tinta>60%"

                if matched:
                    _, d0, t0_val = matched[0]
                    if need_gris and key in det_set:
                        gj = [j for j, _, _ in matched if j in gris_data and key in gris_data[j]]
                        if gj:
                            ig = fino.gris(img)
                            if not any(fino.se_parecen(ig, gris_data[j][key]) for j in gj):
                                out_rows.append((key, "detalle", s_val, "fino", d0, t0_val))
                                continue
                    out_rows.append((key, "bien", s_val, "", d0, t0_val))
                    continue

                first_ref = judge_data[jnames[0]][key]
                if reales_liso(blocks) and not reales_liso(first_ref):
                    out_rows.append((key, "blanco", s_val, best_reason or "blank", best_d, best_t))
                else:
                    out_rows.append((key, "mal", s_val, best_reason or "mal", best_d, best_t))
        return out_rows

    t0 = time.perf_counter()
    with ThreadPoolExecutor(max_workers=args.workers) as ex:
        nested = list(ex.map(run_doc, doc_plan))
    elapsed = time.perf_counter() - t0

    counts = collections.Counter()
    failures = []
    report_items = []
    for rows in nested:
        for key, st, s_val, detail, d, t in rows:
            counts[st] += 1
            if st != "bien":
                failures.append((key, st, detail, d, t))
            report_items.append(
                {
                    "page": key,
                    "status": st,
                    "s": round(s_val, 4),
                    "detail": detail,
                    "distintos": round(d, 4) if d is not None else None,
                    "tinta": round(t, 4) if t is not None else None,
                }
            )

    judged = sum(counts.values())
    bien = counts["bien"]
    print(
        f"SORPRESA (semilla={semilla}): {bien}/{judged} ({100.0 * bien / max(1, judged):.2f}%) "
        f"| bien {bien}  detalle {counts['detalle']}  mal {counts['mal']}  blanco {counts['blanco']}  "
        f"error {counts['error']}  cierre {counts['cierre']}  cuelgue {counts['cuelgue']} "
        f"| total={elapsed:.1f}s | jueces={','.join(jnames)}"
    )
    if args.show_failures and failures:
        print(f"\nPrimeros fallos ({min(args.show_failures, len(failures))}/{len(failures)}):")
        for key, st, detail, d, t in failures[: args.show_failures]:
            ds = f"{100.0 * d:5.1f}%" if d is not None else "    -"
            ts = f"{100.0 * t:5.1f}%" if t is not None else "    -"
            print(f"  {st:7s} d={ds} t={ts}  {key:20s} {detail[:60]}")

    if args.save_report:
        os.makedirs(os.path.dirname(os.path.abspath(args.save_report)), exist_ok=True)
        with open(args.save_report, "w", encoding="utf-8") as f:
            json.dump(
                {
                    "semilla": semilla,
                    "judged": judged,
                    "counts": dict(counts),
                    "judges": jnames,
                    "items": report_items,
                },
                f,
                indent=2,
            )
        print(f"\nReport saved to {args.save_report}")


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--bin", default=DEFAULT_BIN)
    sub = p.add_subparsers(dest="cmd", required=True)

    pc = sub.add_parser("conforme")
    pc.add_argument("--limit", type=int)
    pc.add_argument("--filter")
    pc.add_argument("--timeout", type=float, default=15.0)
    pc.set_defaults(func=cmd_conforme)

    ph = sub.add_parser("hostil")
    ph.add_argument("--limit", type=int)
    ph.add_argument("--filter")
    ph.add_argument("--timeout", type=float, default=5.0)
    ph.set_defaults(func=cmd_hostil)

    pco = sub.add_parser("corrientes")
    pco.add_argument("--limit", type=int)
    pco.add_argument("--timeout", type=float, default=15.0)
    pco.add_argument("--workers", type=int, default=4)
    pco.add_argument("--show-failures", type=int, default=20)
    pco.add_argument("--no-detalle", action="store_true")
    pco.set_defaults(func=cmd_corrientes)

    pm = sub.add_parser("monstruos")
    pm.add_argument("--names", nargs="*")
    pm.add_argument("--lado", type=int, default=1000)
    pm.add_argument("--timeout", type=float, default=30.0)
    pm.set_defaults(func=cmd_monstruos)

    pr = sub.add_parser("reales")
    pr.add_argument("--limit", type=int)
    pr.add_argument("--filter")
    pr.add_argument("--timeout", type=float, default=25.0)
    pr.add_argument("--workers", type=int, default=6)
    pr.add_argument("--show-failures", type=int, default=40)
    pr.add_argument("--build-refs", action="store_true")
    pr.add_argument("--no-detalle", action="store_true")
    pr.add_argument("--save-report")
    pr.set_defaults(func=cmd_reales)

    ps = sub.add_parser("sorpresa")
    ps.add_argument("--semilla", type=int)
    ps.add_argument("--limit", type=int)
    ps.add_argument("--filter")
    ps.add_argument("--timeout", type=float, default=45.0)
    ps.add_argument("--workers", type=int, default=6)
    ps.add_argument("--show-failures", type=int, default=40)
    ps.add_argument("--build-refs", action="store_true")
    ps.add_argument("--no-detalle", action="store_true")
    ps.add_argument("--save-report")
    ps.set_defaults(func=cmd_sorpresa)

    args = p.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
