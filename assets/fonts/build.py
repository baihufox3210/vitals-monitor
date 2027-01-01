#!/usr/bin/env python3
"""Builds the HUD font from Saira SemiCondensed (needs fontTools).

    build.py <folder with SairaSemiCondensed-Medium.ttf and -SemiBold.ttf>

Source: https://github.com/google/fonts/tree/main/ofl/sairasemicondensed
Saira has no tabular figures, so readings would shift whenever a digit changes. This gives all
digits one width and drops the characters the HUD never shows. The result has its own name
because "Saira" is a reserved font name.
"""

import sys
from pathlib import Path

from fontTools import subset
from fontTools.ttLib import TTFont

FAMILY = "Vitals HUD"
DIGIT = 580
TEXT = "".join(map(chr, range(0x20, 0x7F))) + "°–—→↑↓"

source = Path(sys.argv[1])
for style, weight in (("Medium", 500), ("SemiBold", 600)):
    font = TTFont(source / f"SairaSemiCondensed-{style}.ttf")
    options = subset.Options()
    # Kerning would move digits again.
    options.layout_features = ["ccmp"]
    options.name_IDs = ["*"]
    subsetter = subset.Subsetter(options)
    subsetter.populate(text=TEXT)
    subsetter.subset(font)

    names, metrics, outlines = font.getBestCmap(), font["hmtx"], font["glyf"]
    for digit in "0123456789":
        name = names[ord(digit)]
        advance, bearing = metrics[name]
        shift = (DIGIT - advance) // 2
        outline = outlines[name]
        assert not outline.isComposite()
        outline.coordinates.translate((shift, 0))
        outline.recalcBounds(outlines)
        metrics[name] = (DIGIT, bearing + shift)

    table = font["name"]
    table.names = [record for record in table.names if record.nameID in (0, 13, 14)]
    file = f"VitalsHUD-{style}"
    for name_id, text in {
        1: f"{FAMILY} {style}",
        2: "Regular",
        3: file,
        4: f"{FAMILY} {style}",
        6: file,
        16: FAMILY,
        17: style,
    }.items():
        table.setName(text, name_id, 3, 1, 0x409)
    font["OS/2"].usWeightClass = weight
    font["OS/2"].usWidthClass = 5
    font.save(Path(__file__).parent / f"{file}.ttf")
