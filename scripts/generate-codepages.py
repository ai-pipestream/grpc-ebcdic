#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Write src/codepages.rs: the byte-to-Unicode tables of the EBCDIC code pages.

    scripts/generate-codepages.py > src/codepages.rs && rustfmt src/codepages.rs

Seven tables come from the Python codecs of the same name. All others come from
the mapping files that IBM gave to ICU, fetched at a fixed commit. The comment
above each table names its file and the sha256 of it.
"""

import hashlib
import urllib.request

ICU = (
    "https://raw.githubusercontent.com/unicode-org/icu-data/"
    "6eac2f4d349d9f4a0825103bb41845d8e5ab7add/charset/data/ucm/"
)
UNDEFINED = 0xFFFF

PYTHON = [
    (37, "US and Canada. The default"),
    (273, "Germany and Austria"),
    (424, "Hebrew"),
    (500, "international"),
    (875, "Greek"),
    (1026, "Turkish"),
    (1140, "US and Canada with the euro"),
]
FILES = [
    (277, "Denmark and Norway", "ibm-277_P100-1999"),
    (278, "Finland and Sweden", "ibm-278_P100-1999"),
    (280, "Italy", "ibm-280_P100-1999"),
    (284, "Spain and Latin America", "ibm-284_P100-1999"),
    (285, "United Kingdom", "ibm-285_P100-1999"),
    (297, "France", "ibm-297_P100-1999"),
    (838, "Thai", "ibm-838_P100-1995"),
    (870, "Latin-2, Central Europe", "ibm-870_P100-1999"),
    (871, "Iceland", "ibm-871_P100-1999"),
    (1025, "Cyrillic", "ibm-1025_P100-1995"),
    (1047, "Latin-1 Open Systems, z/OS UNIX", "ibm-1047_P100-1995"),
    (1112, "Baltic", "ibm-1112_P100-1995"),
    (1122, "Estonia", "ibm-1122_P100-1999"),
    (1123, "Ukraine", "ibm-1123_P100-1995"),
    (1141, "Germany and Austria with the euro", "ibm-1141_P100-1997"),
    (1142, "Denmark and Norway with the euro", "ibm-1142_P100-1997"),
    (1143, "Finland and Sweden with the euro", "ibm-1143_P100-1997"),
    (1144, "Italy with the euro", "ibm-1144_P100-1997"),
    (1145, "Spain and Latin America with the euro", "ibm-1145_P100-1997"),
    (1146, "United Kingdom with the euro", "ibm-1146_P100-1997"),
    (1147, "France with the euro", "ibm-1147_P100-1997"),
    (1148, "international with the euro", "ibm-1148_P100-1997"),
    (1149, "Iceland with the euro", "ibm-1149_P100-1997"),
    (1153, "Latin-2 with the euro", "ibm-1153_P100-1999"),
    (1154, "Cyrillic with the euro", "ibm-1154_P100-1999"),
    (1155, "Turkish with the euro", "ibm-1155_P100-1999"),
    (1156, "Baltic with the euro", "ibm-1156_P100-1999"),
    (1157, "Estonia with the euro", "ibm-1157_P100-1999"),
    (1158, "Ukraine with the euro", "ibm-1158_P100-1999"),
    (1160, "Thai with the euro", "ibm-1160_P100-1999"),
]


def from_python(name):
    table = []
    for byte in range(256):
        try:
            table.append(ord(bytes([byte]).decode(name)))
        except UnicodeDecodeError:
            table.append(UNDEFINED)
    return table


def from_icu(text):
    """The lines of the map read `<U0041> \\xC1 |0`. Kind 0 maps both ways and
    3 only from the byte, which is the way that is needed here."""
    table = [UNDEFINED] * 256
    lines = text.splitlines()
    for line in lines[lines.index("CHARMAP") + 1 : lines.index("END CHARMAP")]:
        fields = line.split("#")[0].split()
        if not fields or fields[2] not in ("|0", "|3"):
            continue
        scalar, code = fields[0], fields[1]
        if len(code) != 4 or not code.startswith("\\x") or not scalar.startswith("<U"):
            raise ValueError(line)
        byte = int(code[2:], 16)
        if table[byte] != UNDEFINED:
            raise ValueError(f"two characters for byte {byte:#04x}")
        table[byte] = int(scalar[2:-1], 16)
    return table


def main():
    tables = [
        (n, region, "the Python codec of the same name", from_python(f"cp{n:03}"))
        for n, region in PYTHON
    ]
    for number, region, file in FILES:
        with urllib.request.urlopen(f"{ICU}{file}.ucm") as answer:
            data = answer.read()
        source = f"`{file}.ucm`, sha256\n/// `{hashlib.sha256(data).hexdigest()}`"
        tables.append((number, region, source, from_icu(data.decode("utf-8"))))
    tables.sort(key=lambda table: table[0])

    print("// @generated")
    print("// SPDX-License-Identifier: Apache-2.0")
    print()
    print("//! The byte-to-Unicode tables of the EBCDIC code pages, written by")
    print("//! `scripts/generate-codepages.py`. Do not edit.")
    print()
    print("use crate::codec::CodePage;")
    print()
    print("/// Marks a byte the code page leaves unassigned. No character is U+FFFF.")
    print(f"pub(crate) const UNDEFINED: u16 = {UNDEFINED:#06x};")
    print()
    print("/// Every code page of this build, by number.")
    print("pub(crate) static CODE_PAGES: &[CodePage] = &[")
    for number, _, _, _ in tables:
        print(f'CodePage {{ name: "cp{number:03}", table: &CP{number:03} }},')
    print("];")
    for number, region, source, table in tables:
        print(f"\n/// {region[0].upper()}{region[1:]}. From {source}.")
        print(f"static CP{number:03}: [u16; 256] = [")
        print(" ".join(f"{scalar:#06x}," for scalar in table))
        print("];")


if __name__ == "__main__":
    main()
