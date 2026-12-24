#!/usr/bin/env python3
"""Render the Windows brand assets from the original `assets/app.svg`.

Usage: `python scripts/generate-windows-icon.py <logo.png> <icon.ico>`

The rasteriser intentionally understands only the small SVG subset used by the
brand mark: a rounded-rect gradient tile plus round-capped stroke geometry. It
raises on anything else, so an SVG edit cannot silently leave the Windows
icons stale. The ICO holds the usual Windows/DIP ladder (16 through 256 px).
"""

from __future__ import annotations

import math
import re
import sys
import xml.etree.ElementTree as ET
from pathlib import Path

import numpy as np
from PIL import Image, ImageDraw

ROOT = Path(__file__).resolve().parent.parent
SVG_PATH = ROOT / "apps" / "desktop-gpui" / "assets" / "app.svg"
MASTER_SIZE = 1024
LOGO_SIZE = 256
ICO_SIZES = (16, 20, 24, 32, 40, 48, 64, 128, 256)
SUPERSAMPLE = 2
TOKEN_RE = re.compile(r"[A-Za-z]|[-+]?(?:\d*\.\d+|\d+)(?:[eE][-+]?\d+)?")
DEFAULTS = {
    "fill": "black",
    "stroke": "none",
    "stroke-width": "1",
    "stroke-linecap": "butt",
    "stroke-linejoin": "miter",
}


def local_name(tag: str) -> str:
    return tag.rsplit("}", 1)[-1]


def parse_colour(value: str) -> tuple[int, int, int]:
    value = value.strip().lower()
    if value == "white":
        return (255, 255, 255)
    if value == "black":
        return (0, 0, 0)
    if value.startswith("#") and len(value) == 7:
        return tuple(int(value[i : i + 2], 16) for i in (1, 3, 5))
    raise ValueError(f"unsupported SVG colour: {value!r}")


def parse_offset(value: str | None) -> float:
    if value is None:
        return 0.0
    value = value.strip()
    if value.endswith("%"):
        return float(value[:-1]) / 100.0
    return float(value)


def parse_path(data: str) -> list[list[tuple[float, float]]]:
    """Decode the M/L/H/V/Z commands that make up the device line work."""
    tokens = TOKEN_RE.findall(data)
    subpaths: list[list[tuple[float, float]]] = []
    points: list[tuple[float, float]] = []
    current = (0.0, 0.0)
    start = current
    command: str | None = None
    index = 0

    def finish() -> None:
        nonlocal points
        if points:
            subpaths.append(points)
            points = []

    while index < len(tokens):
        token = tokens[index]
        if token.isalpha():
            command = token
            index += 1
            if command.upper() == "Z":
                if points:
                    points.append(start)
                    finish()
                command = None
            continue
        if command is None:
            raise ValueError(f"SVG path number without a command: {token!r}")
        upper = command.upper()
        relative = command.islower()
        if upper == "M":
            x, y = float(tokens[index]), float(tokens[index + 1])
            index += 2
            if relative:
                x, y = x + current[0], y + current[1]
            finish()
            current = start = (x, y)
            points = [current]
            command = "l" if relative else "L"
        elif upper == "L":
            x, y = float(tokens[index]), float(tokens[index + 1])
            index += 2
            if relative:
                x, y = x + current[0], y + current[1]
            current = (x, y)
            points.append(current)
        elif upper == "H":
            x = float(tokens[index])
            index += 1
            if relative:
                x += current[0]
            current = (x, current[1])
            points.append(current)
        elif upper == "V":
            y = float(tokens[index])
            index += 1
            if relative:
                y += current[1]
            current = (current[0], y)
            points.append(current)
        else:
            raise ValueError(f"unsupported SVG path command: {command!r}")
    finish()
    return subpaths


def load_brand(path: Path) -> dict:
    """Read the gradient tile and stroked shapes from the original SVG."""
    root = ET.parse(path).getroot()
    if local_name(root.tag) != "svg":
        raise ValueError(f"{path} is not an SVG document")
    view_box = [float(value) for value in root.attrib["viewBox"].replace(",", " ").split()]
    if len(view_box) != 4 or view_box[2] != view_box[3]:
        raise ValueError("the brand SVG must have a square viewBox with a zero origin")
    if view_box[0] != 0 or view_box[1] != 0:
        raise ValueError("the brand SVG viewBox must start at 0 0")

    gradients: dict[str, dict] = {}
    for element in root.iter():
        if local_name(element.tag) != "linearGradient":
            continue
        stops = [
            (
                parse_offset(stop.get("offset")),
                parse_colour(stop.get("stop-color", "black")),
            )
            for stop in element
            if local_name(stop.tag) == "stop"
        ]
        if len(stops) < 2:
            raise ValueError("a brand gradient needs at least two stops")
        gradients[element.get("id", "")] = {
            "x1": float(element.get("x1", "0")),
            "y1": float(element.get("y1", "0")),
            "x2": float(element.get("x2", "1")),
            "y2": float(element.get("y2", "0")),
            "stops": sorted(stops),
        }

    tile: dict | None = None
    strokes: list[dict] = []

    def visit(element: ET.Element, inherited: dict[str, str]) -> None:
        nonlocal tile
        name = local_name(element.tag)
        attrs = dict(inherited)
        attrs.update(element.attrib)
        if name in ("svg", "g"):
            for child in element:
                visit(child, attrs)
            return
        if name == "defs":
            return
        if name == "rect":
            fill = attrs.get("fill", "none")
            if fill.startswith("url(#"):
                gradient_id = fill[5:-1]
                if tile is not None:
                    raise ValueError("only one gradient tile is supported")
                tile = {
                    "x": float(attrs.get("x", "0")),
                    "y": float(attrs.get("y", "0")),
                    "width": float(attrs["width"]),
                    "height": float(attrs["height"]),
                    "rx": float(attrs.get("rx", "0")),
                    "gradient": gradients[gradient_id],
                }
                return
            if attrs.get("stroke", "none") == "none":
                raise ValueError("a plain filled rect is not part of the brand mark")
            strokes.append(
                {
                    "kind": "rect",
                    "x": float(attrs.get("x", "0")),
                    "y": float(attrs.get("y", "0")),
                    "width": float(attrs["width"]),
                    "height": float(attrs["height"]),
                    "rx": float(attrs.get("rx", "0")),
                    "stroke": attrs["stroke"],
                    "stroke_width": float(attrs.get("stroke-width", "1")),
                    "cap": attrs.get("stroke-linecap", "butt"),
                    "join": attrs.get("stroke-linejoin", "miter"),
                }
            )
            return
        if name == "path":
            if attrs.get("fill", "none") != "none":
                raise ValueError("only stroked paths are part of the brand mark")
            strokes.append(
                {
                    "kind": "path",
                    "points": parse_path(attrs["d"]),
                    "stroke": attrs["stroke"],
                    "stroke_width": float(attrs.get("stroke-width", "1")),
                    "cap": attrs.get("stroke-linecap", "butt"),
                    "join": attrs.get("stroke-linejoin", "miter"),
                }
            )
            return
        raise ValueError(f"unsupported SVG element: <{name}>")

    visit(root, DEFAULTS)
    if tile is None:
        raise ValueError("the brand SVG has no gradient tile")
    return {"view_box": view_box, "tile": tile, "strokes": strokes}


def paint_tile(brand: dict, side: int) -> Image.Image:
    tile = brand["tile"]
    gradient = tile["gradient"]
    view_size = brand["view_box"][2]
    scale = side / view_size
    x, y = tile["x"] * scale, tile["y"] * scale
    width, height = tile["width"] * scale, tile["height"] * scale
    radius = tile["rx"] * scale

    mask = Image.new("L", (side, side), 0)
    ImageDraw.Draw(mask).rounded_rectangle(
        (x, y, x + width - 1, y + height - 1), radius=radius, fill=255
    )

    yy, xx = np.mgrid[0:side, 0:side]
    start_x = x + gradient["x1"] * width
    start_y = y + gradient["y1"] * height
    end_x = x + gradient["x2"] * width
    end_y = y + gradient["y2"] * height
    dx, dy = end_x - start_x, end_y - start_y
    denominator = dx * dx + dy * dy
    if denominator == 0:
        raise ValueError("the brand gradient has no direction")
    t = np.clip(
        ((xx + 0.5 - start_x) * dx + (yy + 0.5 - start_y) * dy) / denominator,
        0.0,
        1.0,
    )
    offsets = np.array([stop[0] for stop in gradient["stops"]], dtype=np.float64)
    colours = np.array([stop[1] for stop in gradient["stops"]], dtype=np.float64)
    channels = [
        np.interp(t, offsets, colours[:, channel]) for channel in range(3)
    ]
    pixels = np.dstack([*channels, np.asarray(mask, dtype=np.float64)])
    return Image.fromarray(np.rint(pixels).astype(np.uint8), "RGBA")


def paint_strokes(brand: dict, side: int) -> Image.Image:
    view_size = brand["view_box"][2]
    scale = side / view_size
    layer = Image.new("RGBA", (side, side), (0, 0, 0, 0))
    draw = ImageDraw.Draw(layer)

    for shape in brand["strokes"]:
        if shape["cap"] != "round" or shape["join"] != "round":
            raise ValueError("the brand SVG rasteriser only supports round caps and joins")
        colour = (*parse_colour(shape["stroke"]), 255)
        line_width = max(1, int(round(shape["stroke_width"] * scale)))
        if shape["kind"] == "rect":
            half = shape["stroke_width"] / 2
            left = (shape["x"] - half) * scale
            top = (shape["y"] - half) * scale
            right = (shape["x"] + shape["width"] + half) * scale
            bottom = (shape["y"] + shape["height"] + half) * scale
            draw.rounded_rectangle(
                (left, top, right, bottom),
                radius=(shape["rx"] + half) * scale,
                outline=colour,
                width=line_width,
            )
            continue
        for points in shape["points"]:
            scaled = [(px * scale, py * scale) for px, py in points]
            if len(scaled) > 1:
                draw.line(scaled, fill=colour, width=line_width, joint="curve")
            # Pillow lines have square ends; discs give SVG's round caps and
            # fill the outside of every corner join as well.
            radius = line_width / 2
            for px, py in scaled:
                draw.ellipse(
                    (px - radius, py - radius, px + radius, py + radius), fill=colour
                )
    return layer


def rasterise(brand: dict, size: int) -> Image.Image:
    side = size * SUPERSAMPLE
    image = paint_tile(brand, side)
    image = Image.alpha_composite(image, paint_strokes(brand, side))
    return image.resize((size, size), Image.Resampling.LANCZOS)


def main() -> int:
    if len(sys.argv) != 3:
        print(
            "usage: generate-windows-icon.py <logo.png> <icon.ico>",
            file=sys.stderr,
        )
        return 2
    logo_path, icon_path = (Path(arg) for arg in sys.argv[1:3])
    brand = load_brand(SVG_PATH)
    master = rasterise(brand, MASTER_SIZE)
    logo_path.parent.mkdir(parents=True, exist_ok=True)
    icon_path.parent.mkdir(parents=True, exist_ok=True)

    logo = master.resize((LOGO_SIZE, LOGO_SIZE), Image.Resampling.LANCZOS)
    logo.save(logo_path, optimize=True)
    frames = [
        master.resize((size, size), Image.Resampling.LANCZOS) for size in ICO_SIZES
    ]
    frames[-1].save(
        icon_path,
        format="ICO",
        sizes=[(size, size) for size in ICO_SIZES],
        append_images=frames,
    )
    print(
        f"{logo_path}: {LOGO_SIZE}x{LOGO_SIZE}; "
        f"{icon_path}: {len(ICO_SIZES)} sizes ({ICO_SIZES[0]}..{ICO_SIZES[-1]})"
    )
    return 0


if __name__ == "__main__":
    sys.exit(main())
