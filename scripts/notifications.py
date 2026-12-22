"""Render Sand's notification demo and verify the composer and notification edges."""

import argparse
import json
from pathlib import Path
import shlex
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
SCENES = ("clear", "limit", "warning", "finished", "blocked", "approval", "queue", "long-error")
STARTUP = ("mounts", "adopt", "history", "signin", "recreate", "resume-error", "start-error")


def check(path, scene):
    elements = json.loads(path.read_text())["elements"]
    # Tern's layout export has DOM paths and rectangles but omits data-role.
    rows = [e for e in elements if e["visible"] and ".sf-dock" in e["path"]
            and ".sf-dock" in e["path"].split(">")[-2]]
    expected = {"clear": 1, "queue": 3}.get(scene, 2)
    if len(rows) != expected:
        raise ValueError(f"{path}: expected {expected} dock rows, got {len(rows)}")
    x, _, width, _ = rows[-1]["rect"]
    dock = next(e for e in elements if e["path"] == rows[-1]["path"].rsplit(">", 1)[0])
    expected_width = min(dock["rect"][2] - 24, 736)
    if abs(width - expected_width) > 1:
        raise ValueError(f"{path}: expected composer width {expected_width}, got {width}")
    for row in rows[:-1]:
        left, _, size, _ = row["rect"]
        if abs(left - x) > 1 or abs(left + size - x - width) > 1:
            raise ValueError(f"{path}: row {left, size} differs from composer {x, width}")
    # The queue scene also has a context meter across the top edge of
    # the composer. Its labels need the extra 10px of composer margin.
    for above, below in zip(rows, rows[1:]):
        meter = scene == "queue" and below is rows[-1]
        if meter and not any(e["visible"] and e["path"].startswith(below["path"] + ">div.sf.sf-meter")
                             for e in elements):
            raise ValueError(f"{path}: missing composer context meter")
        check_gap(path, above, below, 20 if meter else 10)
    if scene == "queue":
        items = [e for e in elements if e["visible"] and e["path"].rpartition(">")[0] == rows[-2]["path"]]
        check_gap(path, items[-2], items[-1], 8)
    print(f"{path.stem}: {len(rows)} rows, left {x:g}, width {width:g}")


def check_gap(path, above, below, expected):
    gap = below["rect"][1] - above["rect"][1] - above["rect"][3]
    if abs(gap - expected) > 1:
        raise ValueError(f"{path}: expected vertical gap {expected}, got {gap}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--video", action="store_true", help="record a tour with ffmpeg")
    parser.add_argument("--startup", action="store_true", help="capture startup questions")
    args = parser.parse_args()
    scenes = list(enumerate(STARTUP, 1) if args.startup else enumerate(SCENES))
    command = " demo --startup" if args.startup else " demo"
    subprocess.run(["cargo", "build"], cwd=ROOT, check=True)
    out = ROOT / "target" / "notifications"
    out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory() as tmp:
        endpoint = str(Path(tmp) / "demo.sock")
        server = subprocess.Popen(["tern", "serve", "--control", endpoint, "--out", str(out)])

        def ctl(*args):
            subprocess.run(["tern", "ctl", "--control", endpoint, *args], check=True,
                           stdout=subprocess.DEVNULL, timeout=30)

        try:
            for _ in range(100):
                if Path(endpoint).exists() or server.poll() is not None:
                    break
                time.sleep(0.1)
            ctl("ready")
            ctl("run", json.dumps(shlex.quote(str(ROOT / "target/debug/sand")) + command))
            for width, height in ([(1050, 580)] if args.video else [(1050, 580), (560, 640)]):
                ctl("resize", str(width), str(height))
                for theme in (["dark"] if args.video else ["dark", "light"]):
                    ctl("appearance", theme)
                    ctl("wait", "500")
                    if args.video:
                        ctl("record", "start", "startup" if args.startup else "notifications", "fps", "30")
                    for number, name in scenes:
                        ctl("key", str(number))
                        # Scenario time can advance before the external PTY answers.
                        time.sleep(0.1)
                        ctl("wait", "500")
                        stem = f"{width}-{theme}-{name}"
                        ctl("shot", stem)
                        check(out / "serve" / (stem + ".layout.json"), name)
                        if args.video:
                            ctl("wait", "1800")
                    if args.video:
                        ctl("record", "stop")
            ctl("key", "Escape")
            ctl("quit")
        finally:
            try:
                server.wait(timeout=3)
            except subprocess.TimeoutExpired:
                server.terminate()
                server.wait()


if __name__ == "__main__":
    main()
