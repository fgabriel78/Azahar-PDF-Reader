"""Rebuild predefined_cjk_cmaps.zlib from a Poppler cMap directory."""

import argparse
from pathlib import Path
import re
import zlib


STEMS = """
    90ms-RKSJ 90msp-RKSJ 90pv-RKSJ 83pv-RKSJ Add-RKSJ Ext-RKSJ EUC UniJIS-UTF16 UniJIS-UCS2
    UniJIS-UCS2-HW
    GBK-EUC GBKp-EUC GB-EUC GBpc-EUC GBK2K UniGB-UCS2 UniGB-UTF16
    B5pc CNS-EUC ETen-B5 ETenms-B5 HKscs-B5 UniCNS-UCS2 UniCNS-UTF16
    KSC-EUC KSCpc-EUC KSCms-UHC KSCms-UHC-HW UniKS-UCS2 UniKS-UTF16
""".split()


def pack(root):
    files = {path.name: path for path in root.glob("Adobe-*/*") if path.is_file()}
    records = {}
    active = set()

    def add(name):
        if name in records:
            return
        if name in active:
            raise ValueError(f"Cyclic usecmap dependency: {name}")
        active.add(name)
        text = re.sub(r"%[^\r\n]*", "", files[name].read_text(encoding="ascii"))
        for base in re.findall(r"/(\S+)\s+usecmap\b", text):
            add(base)
        records[name] = " ".join(text.split())
        active.remove(name)

    for name in ["H", "V"] + [f"{stem}-{mode}" for stem in STEMS for mode in ("H", "V")
                             if stem != "83pv-RKSJ" or mode == "H"]:
        add(name)
    return zlib.compress("".join(f"{name}\0{text}\0" for name, text in records.items()).encode("ascii"), 9)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("cmap_dir", type=Path)
    args = parser.parse_args()
    Path(__file__).with_name("predefined_cjk_cmaps.zlib").write_bytes(pack(args.cmap_dir))
