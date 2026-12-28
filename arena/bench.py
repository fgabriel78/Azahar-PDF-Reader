#!/usr/bin/env python3
"""Cross-platform (Windows/macOS/Linux) benchmark harness for VeloPDF against PDF-Arena corpora.

Does NOT modify anything inside the pdf-arena repository; imports its scoring logic read-only
and executes `velopdf-arena` using `subprocess.run` with timeouts.

Usage:
  python arena/bench.py conforme [--limit N] [--filter SUBSTR]
  python arena/bench.py hostil [--limit N] [--filter SUBSTR]
  python arena/bench.py corrientes [--limit N]
  python arena/bench.py monstruos [--names fractal babel ...]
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

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
ARENA_ROOT = r"C:\Users\fgabr\Dev\pdf-arena"
DEFAULT_BIN = os.path.join(REPO_ROOT, "target", "release", "velopdf-arena.exe")
if not os.path.exists(DEFAULT_BIN):
    DEFAULT_BIN = os.path.join(REPO_ROOT, "target", "release", "velopdf-arena")

sys.path.insert(0, ARENA_ROOT)
sys.path.insert(0, os.path.join(ARENA_ROOT, "medir"))

UMBRAL_CONFORME = 16.0
UMBRAL_JBIG2 = 0.01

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

    with tempfile.TemporaryDirectory(prefix="velopdf_conf_") as tmp:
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

    with tempfile.TemporaryDirectory(prefix="velopdf_hostil_") as tmp:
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

    corpus = os.path.join(ARENA_ROOT, "out", "corrientes")
    with open(os.path.join(corpus, "indice.json")) as f:
        indice = json.load(f)
    lado = indice["lado"]
    paginas = indice["paginas"]
    if args.limit:
        paginas = paginas[: args.limit]

    ok = 0
    fail_by_tipo = collections.Counter()
    total_by_tipo = collections.Counter()
    failures = []

    with tempfile.TemporaryDirectory(prefix="velopdf_corr_") as tmp:
        for idx, entry in enumerate(paginas):
            tipos = entry.get("tipos", [])
            umbral = entry.get("umbral", 0.025)
            for t in tipos:
                total_by_tipo[t] += 1

            pdf = os.path.join(corpus, f"p{idx:02d}.pdf")
            ref_path = os.path.join(corpus, f"p{idx:02d}.ppm")
            prefix = os.path.join(tmp, f"c{idx}")
            rc, _out, _err, _dt, timed_out = run_adapter(args.bin, pdf, lado, prefix, [1], args.timeout)
            ppm = prefix + "_p1.ppm"

            if timed_out or is_crash_returncode(rc) or not os.path.exists(ppm):
                status = "cuelgue" if timed_out else ("cierre" if is_crash_returncode(rc) else "error")
                for t in tipos:
                    fail_by_tipo[t] += 1
                failures.append((idx, status, 100.0, tipos))
                continue

            suyo = leer_ppm(ppm)
            ref = leer_ppm(ref_path)
            if suyo.shape != ref.shape:
                for t in tipos:
                    fail_by_tipo[t] += 1
                failures.append((idx, f"shape({suyo.shape}!={ref.shape})", 100.0, tipos))
                continue

            d = corrientes.distintos(suyo, ref)
            if d <= umbral:
                ok += 1
            else:
                for t in tipos:
                    fail_by_tipo[t] += 1
                failures.append((idx, "mal", round(100.0 * d, 2), tipos))

    print(f"CORRIENTES: {ok}/{len(paginas)} ({100.0 * ok / max(1, len(paginas)):.1f}%)")
    if fail_by_tipo:
        print("Fallos por tipo de elemento (peor primero):")
        for tipo, cnt in fail_by_tipo.most_common():
            tot = total_by_tipo[tipo]
            print(f"  {tipo:28s} {cnt:3d}/{tot:<3d} fallos ({100.0*cnt/tot:.0f}%)")
    if args.show_failures and failures:
        print("\nPrimeros fallos:")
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
    with tempfile.TemporaryDirectory(prefix="velopdf_mon_") as tmp:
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
    pco.add_argument("--show-failures", type=int, default=20)
    pco.set_defaults(func=cmd_corrientes)

    pm = sub.add_parser("monstruos")
    pm.add_argument("--names", nargs="*")
    pm.add_argument("--lado", type=int, default=1000)
    pm.add_argument("--timeout", type=float, default=30.0)
    pm.set_defaults(func=cmd_monstruos)

    args = p.parse_args()
    args.func(args)


if __name__ == "__main__":
    main()
