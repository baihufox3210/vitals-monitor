#!/usr/bin/env python3
"""Minimal CLI fixture for the real HudSession's Process and StdioCollector objects."""
import json
import sys
from pathlib import Path

tiles = [
    {"metric": "gpu", "enabled": True, "fields": [{"id": "temp", "enabled": True}]},
    {"metric": "cpu", "enabled": True, "fields": []},
]
args = sys.argv[1:]
if args == ["--read-config"]:
    count = Path.home() / "reads"
    n = int(count.read_text()) + 1 if count.exists() else 1
    count.write_text(str(n))
    if n == 2:
        sys.exit("settings unavailable")
    if n == 3:
        tiles.reverse()
        tiles[0]["enabled"] = False
    reply = {"target": "game", "tiles": tiles, "capabilities": ["patch", "tile_patch"]}
elif args[:2] == ["--control", "apply"]:
    patch = json.loads(args[2])
    assert set(patch) == {"tiles"}
    if patch["tiles"]["draft"][0]["metric"] == "gpu":
        sys.exit("tile order changed; reload settings")
    assert patch["tiles"]["base"] == tiles
    tiles.reverse()
    tiles[1]["fields"][0]["enabled"] = False
    assert patch["tiles"]["draft"] == tiles
    tiles[0]["enabled"] = False  # Concurrent edit made in GTK.
    reply = {"tiles": tiles}
elif args == ["--control", "status"]:
    count = Path.home() / "polls"
    n = int(count.read_text()) + 1 if count.exists() else 1
    count.write_text(str(n))
    # The second poll is stale. Its reply must be ignored after a stop request.
    if n <= 2:
        report = {"active": True, "current": {"samples": n}}
    else:
        report = {"active": False, "last": {"samples": 7}}
    reply = {"rows": [], "recording": report}
elif args == ["--control", "record-stop"]:
    reply = {"active": False, "saving": True}
else:
    raise SystemExit(f"unexpected CLI request {args}")
print(json.dumps(reply))
