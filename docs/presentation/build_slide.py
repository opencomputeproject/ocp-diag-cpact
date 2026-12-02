"""Build the single-slide CPACT overview deck.

Regenerate with::

    python docs/presentation/build_slide.py

The script is deterministic and offline: it rewrites ``CPACT_Overview.pptx``
next to this file from the content declared below, so the deck is always
reproducible from source rather than hand-edited.

Content is grounded in the repository (scoring weights from
``spec/input/score_weights.json``, schema versions under ``spec/schema/``,
connection types in ``cpact/system_connections/``). Keep it that way: no
invented adoption numbers, benchmarks or customer names.
"""

from __future__ import annotations

from pathlib import Path

from pptx import Presentation
from pptx.dml.color import RGBColor
from pptx.enum.shapes import MSO_SHAPE
from pptx.enum.text import MSO_ANCHOR, PP_ALIGN
from pptx.util import Inches, Pt

OUTPUT = Path(__file__).with_name("CPACT_Overview.pptx")

SLIDE_W = 13.333
SLIDE_H = 7.5

INK = RGBColor(0x0F, 0x1B, 0x2D)
PAPER = RGBColor(0xFF, 0xFF, 0xFF)
CARD_BG = RGBColor(0xF7, 0xF9, 0xFC)
CARD_LINE = RGBColor(0xDB, 0xE3, 0xED)
BODY_TEXT = RGBColor(0x24, 0x33, 0x47)
MUTED_TEXT = RGBColor(0x5A, 0x6B, 0x80)
HEADER_SUB = RGBColor(0xC3, 0xD2, 0xE4)

RED = RGBColor(0xC0, 0x39, 0x2B)
BLUE = RGBColor(0x1B, 0x6E, 0xC2)
TEAL = RGBColor(0x13, 0x8D, 0x75)
PURPLE = RGBColor(0x7D, 0x3C, 0x98)
AMBER = RGBColor(0xB9, 0x77, 0x0E)

FONT = "Segoe UI"

BULLET = "\u25aa"
DOT = "\u00b7"
ARROW = "\u2192"


def _no_autofit(text_frame) -> None:
    """Disable PowerPoint autofit so declared point sizes are honoured."""
    body = text_frame._txBody
    bodyPr = body.find(
        "{http://schemas.openxmlformats.org/drawingml/2006/main}bodyPr"
    )
    for tag in ("normAutofit", "spAutoFit"):
        node = bodyPr.find(
            "{http://schemas.openxmlformats.org/drawingml/2006/main}" + tag
        )
        if node is not None:
            bodyPr.remove(node)


def _indent(paragraph, left_in: float, first_line_in: float) -> None:
    """Apply a hanging indent so wrapped bullet lines align under the text."""
    pPr = paragraph._p.get_or_add_pPr()
    pPr.set("marL", str(int(Inches(left_in))))
    pPr.set("indent", str(int(Inches(first_line_in))))


def add_rect(slide, x, y, w, h, fill, line=None, shape=MSO_SHAPE.RECTANGLE,
             adjust=None):
    box = slide.shapes.add_shape(shape, Inches(x), Inches(y), Inches(w), Inches(h))
    box.shadow.inherit = False
    if fill is None:
        box.fill.background()
    else:
        box.fill.solid()
        box.fill.fore_color.rgb = fill
    if line is None:
        box.line.fill.background()
    else:
        box.line.color.rgb = line
        box.line.width = Pt(0.75)
    if adjust is not None and box.adjustments:
        box.adjustments[0] = adjust
    box.text_frame.text = ""
    _no_autofit(box.text_frame)
    return box


def add_text(slide, x, y, w, h, anchor=MSO_ANCHOR.TOP):
    box = slide.shapes.add_textbox(Inches(x), Inches(y), Inches(w), Inches(h))
    tf = box.text_frame
    tf.word_wrap = True
    tf.margin_left = 0
    tf.margin_right = 0
    tf.margin_top = 0
    tf.margin_bottom = 0
    tf.vertical_anchor = anchor
    _no_autofit(tf)
    return tf


def write_line(tf, text, *, first, size, bold=False, color=BODY_TEXT,
               space_before=0, space_after=2, align=PP_ALIGN.LEFT,
               left_in=0.0, first_line_in=0.0, italic=False,
               line_spacing=0.90, lead=None, lead_color=None):
    """Write one paragraph; ``lead`` is an optional bold run placed first."""
    p = tf.paragraphs[0] if first else tf.add_paragraph()
    p.alignment = align
    p.space_before = Pt(space_before)
    p.space_after = Pt(space_after)
    p.line_spacing = line_spacing
    if left_in or first_line_in:
        _indent(p, left_in, first_line_in)

    segments = []
    if lead:
        segments.append((lead, True, lead_color or color))
    segments.append((text, bold, color))
    for value, is_bold, rgb in segments:
        run = p.add_run()
        run.text = value
        run.font.name = FONT
        run.font.size = Pt(size)
        run.font.bold = is_bold
        run.font.italic = italic
        run.font.color.rgb = rgb
    return p


def render_body(tf, entries, accent):
    """Render a card body from (kind, text) entries.

    kind ``h`` = sub-heading, ``b`` = bullet, ``s`` = sub-bullet,
    ``n`` = plain note line. A ``b`` entry may use ``lead||rest`` to bold the
    lead-in phrase.
    """
    first = True
    for kind, text in entries:
        if kind == "h":
            write_line(tf, text.upper(), first=first, size=9.5, bold=True,
                       color=accent, space_before=0 if first else 4,
                       space_after=3)
        elif kind == "b":
            lead, _, rest = text.partition("||")
            if rest:
                write_line(tf, rest, first=first, size=10, space_after=3,
                           left_in=0.17, first_line_in=-0.17,
                           lead=f"{BULLET}  {lead}", lead_color=accent)
            else:
                write_line(tf, f"{BULLET}  {text}", first=first, size=10,
                           space_after=3, left_in=0.17, first_line_in=-0.17)
        elif kind == "s":
            write_line(tf, f"{ARROW}  {text}", first=first, size=9.5,
                       color=MUTED_TEXT, space_after=3,
                       left_in=0.34, first_line_in=-0.17)
        else:
            write_line(tf, text, first=first, size=9.5, italic=True,
                       color=MUTED_TEXT, space_before=4, space_after=0)
        first = False


def add_card(slide, x, y, w, h, number, title, accent, entries):
    add_rect(slide, x, y, w, h, CARD_BG, CARD_LINE,
             shape=MSO_SHAPE.ROUNDED_RECTANGLE, adjust=0.035)
    add_rect(slide, x, y, w, 0.40, accent,
             shape=MSO_SHAPE.ROUNDED_RECTANGLE, adjust=0.28)
    add_rect(slide, x, y + 0.22, w, 0.18, accent)

    head = add_text(slide, x + 0.18, y + 0.09, w - 0.36, 0.26,
                    anchor=MSO_ANCHOR.MIDDLE)
    write_line(head, f"{number}  {DOT}  {title}", first=True, size=11.5,
               bold=True, color=PAPER, space_after=0)

    body = add_text(slide, x + 0.18, y + 0.52, w - 0.36, h - 0.66)
    render_body(body, entries, accent)


def build_header(slide):
    add_rect(slide, 0, 0, SLIDE_W, 0.90, INK)
    add_rect(slide, 0, 0.88, SLIDE_W, 0.045, BLUE)

    title = add_text(slide, 0.35, 0.09, 9.6, 0.38)
    write_line(title, f"CPACT  {DOT}  Cloud Processor Accessibility Compliance Tool",
               first=True, size=20, bold=True, color=PAPER, space_after=0)

    thesis = add_text(slide, 0.35, 0.50, 9.8, 0.32)
    write_line(
        thesis,
        "One spec-driven, vendor-neutral way to prove a CPU is debuggable, "
        "observable and updatable " + DOT + " before it ever reaches the fleet.",
        first=True, size=11, color=HEADER_SUB, space_after=0,
    )

    badge = add_text(slide, 10.30, 0.18, 2.68, 0.52, anchor=MSO_ANCHOR.MIDDLE)
    write_line(badge, "Open Compute Project", first=True, size=10.5, bold=True,
               color=PAPER, align=PP_ALIGN.RIGHT, space_after=1)
    write_line(badge, "ocp-diag-cpact", first=False, size=9.5,
               color=HEADER_SUB, align=PP_ALIGN.RIGHT, space_after=0)


def build_footer(slide):
    y = 7.00
    add_rect(slide, 0, y, SLIDE_W, SLIDE_H - y, INK)
    stats = [
        ("Focus areas", "Debug " + DOT + " Telemetry " + DOT + " FW Update " + DOT + " RAS"),
        ("Connectivity", "Local " + DOT + " In-band SSH " + DOT + " Redfish/BMC " + DOT + " Tunnel"),
        ("Scoring weights", "40 schema / 30 map / 30 execution (+ profile)"),
        ("Recipe schema", "versioned 0.7 " + ARROW + " 0.8, Draft-7 JSON Schema"),
    ]
    width = (SLIDE_W - 0.70) / len(stats)
    for i, (label, value) in enumerate(stats):
        tf = add_text(slide, 0.35 + i * width, y + 0.07, width - 0.20, 0.38)
        write_line(tf, label.upper(), first=True, size=7.5, bold=True,
                   color=BLUE, space_after=1)
        write_line(tf, value, first=False, size=9, color=HEADER_SUB,
                   space_after=0)


def build() -> Path:
    prs = Presentation()
    prs.slide_width = Inches(SLIDE_W)
    prs.slide_height = Inches(SLIDE_H)
    slide = prs.slides.add_slide(prs.slide_layouts[6])

    add_rect(slide, 0, 0, SLIDE_W, SLIDE_H, PAPER)
    build_header(slide)

    left = 0.35
    gap = 0.18
    row1_y, row1_h = 1.02, 2.90
    row2_y, row2_h = 4.00, 2.90
    w3 = (SLIDE_W - 2 * left - 2 * gap) / 3
    w2 = (SLIDE_W - 2 * left - gap) / 2

    add_card(
        slide, left, row1_y, w3, row1_h, "1", "THE PROBLEM", RED,
        [
            ("b", "Every CPU supplier exposes debug, telemetry and firmware "
                  "update differently: different interfaces, commands and log "
                  "formats."),
            ("b", "Hyperscalers re-qualify every supplier by hand, with bespoke "
                  "scripts per vendor and per generation."),
            ("b", "\"Accessible\" is asserted in a specification document and "
                  "never proven against real silicon."),
            ("b", "Gaps surface late: at fleet scale, mid-incident, when a CPU "
                  "cannot be debugged in place."),
            ("b", "Result: slow triage, stranded capacity, and no objective way "
                  "to compare one supplier with another."),
        ],
    )

    add_card(
        slide, left + w3 + gap, row1_y, w3, row1_h, "2", "WHY WE BUILT CPACT",
        BLUE,
        [
            ("b", "Turn hyperscaler accessibility requirements into an "
                  "executable, versioned specification."),
            ("b", "Cover what decides fleet serviceability: Debug, Telemetry, "
                  "impact-less FW update and RAS."),
            ("b", "Let suppliers self-certify before silicon ships, rather than "
                  "the operator finding gaps later."),
            ("b", "One shared, vendor-neutral contract under OCP instead of N "
                  "bilateral agreements."),
            ("b", "The same recipes run in-band, out-of-band or through a "
                  "tunnel, so lab and fleet agree."),
            ("n", "Not a benchmark, and not a replacement for vendor diagnostics."),
        ],
    )

    add_card(
        slide, left + 2 * (w3 + gap), row1_y, w3, row1_h, "3",
        "WHAT IT DOES " + DOT + " WHAT YOU GAIN", TEAL,
        [
            ("b", "YAML scenario recipes||, grouped by domain " + ARROW +
                  " compliance as code: reviewable and diffable."),
            ("b", "Four connectivity paths||, discovered and cached " + ARROW +
                  " exercises the box the way the fleet reaches it."),
            ("b", "Draft-7 schema validation|| per recipe " + ARROW +
                  " recipes stay portable as the spec moves 0.7 " + ARROW + " 0.8."),
            ("b", "Weighted scoring|| with nested roll-up " + ARROW +
                  " a comparable number, not a bare pass/fail."),
            ("b", "Logs, reports and score output|| " + ARROW +
                  " an auditable evidence trail for every run."),
            ("b", "Tag, group and ID filtering||, Docker execution " + ARROW +
                  " scales to large suites."),
        ],
    )

    add_card(
        slide, left, row2_y, w2, row2_h, "4",
        "AI IN CPACT " + DOT + " TODAY AND NEXT", PURPLE,
        [
            ("h", "Today " + DOT + " AI assists the people around the tool"),
            ("b", "The JSON Schema gives an AI assistant the exact grammar of a "
                  "recipe, so scenarios are drafted, completed and reviewed far "
                  "faster than by hand."),
            ("b", "AI-assisted review of recipe diffs and spec changes, plus "
                  "triage help when reading large CPACT and workload logs."),
            ("b", "CPACT itself ships no model: execution and scoring stay "
                  "deterministic, reproducible and auditable."),
            ("h", "Next " + DOT + " on the roadmap"),
            ("b", "Natural language " + ARROW + " validated recipe via the "
                  "schema, and AI log analysis that names the failing step and a "
                  "likely root cause."),
            ("b", "Behavioural drift detection across firmware revisions, and a "
                  "coverage advisor for what the suite is not yet exercising."),
        ],
    )

    add_card(
        slide, left + w2 + gap, row2_y, w2, row2_h, "5",
        "HOW IT CHANGES VALIDATION", AMBER,
        [
            ("b", "Compliance as code: the requirement and the test that proves "
                  "it become one version-controlled artifact, reviewed like any "
                  "other change."),
            ("b", "Comparable scores across vendors and CPU generations, so "
                  "procurement and architecture decisions rest on evidence "
                  "rather than datasheet assertions."),
            ("b", "Shift-left: accessibility failures are found at bring-up by "
                  "the supplier, not at fleet scale by the operator during an "
                  "incident."),
            ("b", "Repeatable and machine-readable, so accessibility becomes a "
                  "continuous gate in CI instead of a one-off audit."),
            ("b", "Open governance under OCP: suppliers and hyperscalers evolve "
                  "one specification together, in the open."),
        ],
    )

    build_footer(slide)

    prs.save(OUTPUT)
    return OUTPUT


if __name__ == "__main__":
    path = build()
    print(f"Wrote {path}")
