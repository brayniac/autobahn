// Checks the theme stylesheet, web/src/theme.css (AB-172):
// - it has a light set and a prefers-color-scheme: dark set, and the dark
//   set redefines every colour the light set has;
// - every text-over-colour pair listed below is at least 4.5:1 in both
//   sets (WCAG 2.x contrast ratio);
// - no other stylesheet, component, script or template in the UI has a hex
//   colour, so the meaning colours (badges, workstreams, heatmap, charts)
//   come only from the theme's variables.
// `THEME_CONTRAST_TABLE=1 npx vitest run test/theme.test.ts --silent=false`
// prints the measured ratios as a markdown table,
// which is how the table in docs/journal/2026-12-10-web-ui-theme.md was made.
import { readdirSync, readFileSync, statSync } from "node:fs";
import { join, relative } from "node:path";
import { describe, expect, it } from "vitest";

const WEB = join(import.meta.dirname, "..");
const ROOT = join(WEB, "..");
const SERVER = join(ROOT, "crates/autobahn-server");
const THEME = join(WEB, "src/theme.css");
const css = readFileSync(THEME, "utf8");

/** The declarations of the first `:root { ... }` block in `text`. */
function rootVars(text: string): Map<string, string> {
  const m = text.match(/:root\s*\{([^}]*)\}/);
  if (!m) throw new Error("no :root block");
  const out = new Map<string, string>();
  for (const d of m[1].replace(/\/\*[\s\S]*?\*\//g, "").split(";")) {
    const kv = d.match(/^\s*(--[\w-]+)\s*:\s*(.+?)\s*$/s);
    if (kv) out.set(kv[1], kv[2]);
  }
  return out;
}

const DARK_MEDIA = "@media (prefers-color-scheme: dark)";
const light = rootVars(css);
const darkStart = css.indexOf(DARK_MEDIA);
const dark = darkStart >= 0 ? rootVars(css.slice(darkStart)) : new Map();

const isColour = (v: string) => /^(#[0-9a-f]{3,8}|rgb\()/i.test(v);

function rgb(hex: string): [number, number, number] {
  let h = hex.replace("#", "");
  if (h.length === 3) h = [...h].map((c) => c + c).join("");
  if (h.length !== 6) throw new Error(`not an opaque hex colour: ${hex}`);
  return [0, 2, 4].map((i) => parseInt(h.slice(i, i + 2), 16)) as [
    number,
    number,
    number,
  ];
}

function luminance(hex: string): number {
  const [r, g, b] = rgb(hex).map((c) => {
    const s = c / 255;
    return s <= 0.04045 ? s / 12.92 : ((s + 0.055) / 1.055) ** 2.4;
  });
  return 0.2126 * r + 0.7152 * g + 0.0722 * b;
}

function contrast(a: string, b: string): number {
  const [x, y] = [luminance(a), luminance(b)].sort((p, q) => q - p);
  return (x + 0.05) / (y + 0.05);
}

/** Every place text is drawn over a colour: [text, background, where]. */
const PAIRS: [string, string, string][] = [
  ["--text", "--bg", "body text on the page"],
  ["--text", "--surface", "table cell, card, markdown"],
  ["--text", "--surface-sunken", "table header"],
  ["--text", "--column-bg", "board column heading"],
  ["--text", "--code-bg", "code block in markdown"],
  ["--muted", "--bg", "muted note on the page"],
  ["--muted", "--surface", "muted text in a cell or card"],
  ["--muted", "--column-bg", "muted text in a board column"],
  ["--link", "--bg", "link on the page"],
  ["--link", "--surface", "link in a cell or card"],
  ["--header-text", "--header-bg", "header link"],
  ["--header-muted", "--header-bg", "header read-only label"],
  ["--text", "--tag-bg", "label tag"],
  ["--text", "--tag-proposed", "proposed tag"],
  ["--text", "--tag-held", "held tag"],
  ["--text", "--tag-p0", "P0 tag"],
  ["--text", "--tag-p1", "P1 tag"],
  ["--badge-needs-you-text", "--badge-needs-you-bg", "badge Needs you"],
  ["--badge-with-lead-text", "--badge-with-lead-bg", "badge With lead"],
  ["--badge-moving-text", "--badge-moving-bg", "badge Moving"],
  ["--badge-waiting-text", "--badge-waiting-bg", "badge Waiting"],
  ["--badge-ready-text", "--badge-ready-bg", "badge Ready"],
  [
    "--badge-quiet-text",
    "--badge-quiet-bg",
    "badge Quiet and project statuses",
  ],
  ...Array.from({ length: 10 }, (_, i): [string, string, string] => [
    "--ws-text",
    `--ws${i}`,
    `workstream ${i}`,
  ]),
  ["--heat-label", "--surface", "heatmap labels"],
  ["--chart-text", "--surface", "chart axis and legend text"],
];

describe("theme.css", () => {
  it("sets color-scheme and has a light and a dark set", () => {
    expect(css).toMatch(/color-scheme:\s*light dark/);
    expect(light.size).toBeGreaterThan(0);
    expect(darkStart).toBeGreaterThan(css.indexOf(":root"));
  });

  it("redefines every light colour in the dark set", () => {
    const colours = [...light].filter(([, v]) => isColour(v)).map(([k]) => k);
    expect(colours.length).toBeGreaterThan(40);
    for (const k of colours) {
      expect(dark.has(k), `${k} missing from the dark set`).toBe(true);
    }
  });

  it("has the meaning colours", () => {
    for (const k of [
      ...[
        "needs-you",
        "with-lead",
        "moving",
        "waiting",
        "ready",
        "quiet",
      ].flatMap((b) =>
        ["bg", "text", "border"].map((p) => `--badge-${b}-${p}`),
      ),
      ...Array.from({ length: 10 }, (_, i) => `--ws${i}`),
      ...Array.from({ length: 5 }, (_, i) => `--heat-${i}`),
      "--chart-attempts",
      "--chart-reviews",
      "--chart-lead",
      "--chart-tokens",
    ]) {
      expect(light.has(k), `${k} missing`).toBe(true);
    }
  });

  for (const [name, set] of [
    ["light", light],
    ["dark", dark],
  ] as const) {
    it(`text over colour is at least 4.5:1 in the ${name} set`, () => {
      const rows: string[] = [];
      for (const [fg, bg, where] of PAIRS) {
        const f = set.get(fg);
        const b = set.get(bg);
        expect(f, `${name} ${fg}`).toBeDefined();
        expect(b, `${name} ${bg}`).toBeDefined();
        const r = contrast(f!, b!);
        rows.push(`| ${where} | ${fg} ${f} | ${bg} ${b} | ${r.toFixed(2)} |`);
        expect(r, `${name}: ${where}, ${fg} on ${bg}`).toBeGreaterThanOrEqual(
          4.5,
        );
      }
      if (process.env.THEME_CONTRAST_TABLE) {
        console.log(
          [
            `${name}:`,
            "| Where | Text | Background | Ratio |",
            "|---|---|---|---|",
          ]
            .concat(rows)
            .join("\n"),
        );
      }
    });
  }

  // Derives the text/background pair of every `color: var(--x)` rule and
  // checks it is one of PAIRS. The background is the rule's own
  // `background`, else the one the selector sits on (CONTEXT), else the
  // page background.
  it("every colour/background pair in its rules is in PAIRS", () => {
    const CONTEXT: [RegExp, string][] = [
      [/\bheader\b/, "--header-bg"],
      [/\.col\b/, "--column-bg"],
      [/\.md pre\b/, "--code-bg"],
      [/\bth\b/, "--surface-sunken"],
      [/\b(td|table|\.card|\.md|\.heatmap|\.chart)\b/, "--surface"],
    ];
    const known = new Set(PAIRS.map(([f, b]) => `${f} ${b}`));
    const rules = css
      .slice(css.indexOf("/* ---- 2."))
      .replace(/\/\*[\s\S]*?\*\//g, "");
    const seen: string[] = [];
    for (const m of rules.matchAll(/([^{}]+)\{([^{}]*)\}/g)) {
      const fg = m[2].match(/(?:^|[;\s])color:\s*var\((--[\w-]+)\)/)?.[1];
      if (!fg) continue;
      const own = m[2].match(/background(?:-color)?:\s*var\((--[\w-]+)\)/)?.[1];
      // The chip text is set once; each .wsN rule sets its own background,
      // and PAIRS holds --ws-text on every --wsN.
      if (fg === "--ws-text") continue;
      for (const sel of m[1].split(",").map((x) => x.trim())) {
        const bg = own ?? CONTEXT.find(([re]) => re.test(sel))?.[1] ?? "--bg";
        seen.push(`${sel}: ${fg} on ${bg}`);
        expect(
          known.has(`${fg} ${bg}`),
          `${sel}: ${fg} on ${bg} is not in PAIRS`,
        ).toBe(true);
      }
    }
    expect(seen.length).toBeGreaterThan(8);
  });

  it("uses variables, not hex colours, in its rules", () => {
    const rules = css.slice(css.indexOf("/* ---- 2."));
    expect(rules).not.toMatch(/#[0-9a-f]{3,8}\b/i);
  });
});

function files(dir: string, ext: RegExp): string[] {
  return readdirSync(dir).flatMap((f) => {
    const p = join(dir, f);
    if (statSync(p).isDirectory()) return files(p, ext);
    return ext.test(f) ? [p] : [];
  });
}

// A colour literal: hex, a colour function, or a CSS named colour.
// transparent, currentColor and inherit are allowed.
const NAMED = [
  "aliceblue",
  "antiquewhite",
  "aqua",
  "aquamarine",
  "azure",
  "beige",
  "bisque",
  "black",
  "blanchedalmond",
  "blue",
  "blueviolet",
  "brown",
  "burlywood",
  "cadetblue",
  "chartreuse",
  "chocolate",
  "coral",
  "cornflowerblue",
  "cornsilk",
  "crimson",
  "cyan",
  "darkblue",
  "darkcyan",
  "darkgoldenrod",
  "darkgray",
  "darkgrey",
  "darkgreen",
  "darkkhaki",
  "darkmagenta",
  "darkolivegreen",
  "darkorange",
  "darkorchid",
  "darkred",
  "darksalmon",
  "darkseagreen",
  "darkslateblue",
  "darkslategray",
  "darkslategrey",
  "darkturquoise",
  "darkviolet",
  "deeppink",
  "deepskyblue",
  "dimgray",
  "dimgrey",
  "dodgerblue",
  "firebrick",
  "floralwhite",
  "forestgreen",
  "fuchsia",
  "gainsboro",
  "ghostwhite",
  "gold",
  "goldenrod",
  "gray",
  "grey",
  "green",
  "greenyellow",
  "honeydew",
  "hotpink",
  "indianred",
  "indigo",
  "ivory",
  "khaki",
  "lavender",
  "lavenderblush",
  "lawngreen",
  "lemonchiffon",
  "lightblue",
  "lightcoral",
  "lightcyan",
  "lightgoldenrodyellow",
  "lightgray",
  "lightgrey",
  "lightgreen",
  "lightpink",
  "lightsalmon",
  "lightseagreen",
  "lightskyblue",
  "lightslategray",
  "lightslategrey",
  "lightsteelblue",
  "lightyellow",
  "lime",
  "limegreen",
  "linen",
  "magenta",
  "maroon",
  "mediumaquamarine",
  "mediumblue",
  "mediumorchid",
  "mediumpurple",
  "mediumseagreen",
  "mediumslateblue",
  "mediumspringgreen",
  "mediumturquoise",
  "mediumvioletred",
  "midnightblue",
  "mintcream",
  "mistyrose",
  "moccasin",
  "navajowhite",
  "navy",
  "oldlace",
  "olive",
  "olivedrab",
  "orange",
  "orangered",
  "orchid",
  "palegoldenrod",
  "palegreen",
  "paleturquoise",
  "palevioletred",
  "papayawhip",
  "peachpuff",
  "peru",
  "pink",
  "plum",
  "powderblue",
  "purple",
  "rebeccapurple",
  "red",
  "rosybrown",
  "royalblue",
  "saddlebrown",
  "salmon",
  "sandybrown",
  "seagreen",
  "seashell",
  "sienna",
  "silver",
  "skyblue",
  "slateblue",
  "slategray",
  "slategrey",
  "snow",
  "springgreen",
  "steelblue",
  "tan",
  "teal",
  "thistle",
  "tomato",
  "turquoise",
  "violet",
  "wheat",
  "white",
  "whitesmoke",
  "yellow",
  "yellowgreen",
];
const HEX = /#[0-9a-f]{3}(?:[0-9a-f]{3})?(?:[0-9a-f]{2})?\b/i;
const FUNC = /\b(?:rgba?|hsla?|hwb|lab|lch|oklab|oklch|color)\(/i;
/** The first colour literal in `text`, or undefined. Named colours count
 * only as the value of a colour property in CSS (`color: red`) or as a
 * quoted string in a script (`"red"`), to avoid matching prose. */
function colourLiteral(text: string, file: string): string | undefined {
  const named = NAMED.join("|");
  const re =
    file.endsWith(".js") || file.endsWith(".ts")
      ? new RegExp(`["'\`](?:${named})["'\`]`, "i")
      : new RegExp(
          `(?:color|background(?:-color)?|fill|stroke|border(?:-[a-z]+)?|outline(?:-color)?)\\s*:\\s*[^;{}]*\\b(?:${named})\\b`,
          "i",
        );
  const hit = text.match(HEX) ?? text.match(FUNC) ?? text.match(re);
  if (hit) return hit[0];
  if (file.endsWith(".svelte")) {
    // Colours assigned in a component's script are quoted names.
    const quoted = new RegExp(`["'\`](?:${named})["'\`]`, "i");
    for (const m of text.matchAll(/<script\b[^>]*>([\s\S]*?)<\/script>/g)) {
      const q = m[1].match(quoted);
      if (q) return q[0];
    }
  }
  return undefined;
}

describe("no colour literal outside theme.css", () => {
  const sources = [
    ...files(join(WEB, "src"), /\.(css|svelte|ts)$/).filter(
      (p) => p !== THEME && !p.includes("/types/"),
    ),
    join(SERVER, "static/charts.js"),
  ];
  for (const p of sources) {
    it(relative(ROOT, p), () => {
      const text = readFileSync(p, "utf8");
      const hit = colourLiteral(text, p);
      expect(hit, `${relative(ROOT, p)} has ${hit}`).toBeUndefined();
    });
  }

  for (const p of files(join(SERVER, "templates/web"), /\.html$/)) {
    it(`${relative(ROOT, p)} has no inline style`, () => {
      const text = readFileSync(p, "utf8");
      expect(text).not.toMatch(/<style\b/);
      expect(text).not.toMatch(/\sstyle=/);
    });
  }
});

describe("tables in the Svelte pages", () => {
  for (const p of files(join(WEB, "src"), /\.svelte$/)) {
    it(`${relative(ROOT, p)}: every <table> sits in a .scroll-x box`, () => {
      const text = readFileSync(p, "utf8");
      for (const m of text.matchAll(/<table\b/g)) {
        const before = text.slice(0, m.index).trimEnd();
        expect(before.endsWith('<div class="scroll-x">'), `${p}`).toBe(true);
      }
    });
  }
});
