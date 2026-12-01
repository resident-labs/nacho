/**
 * @typedef {import("./types.js").ThemePatch} ThemePatch
 * @typedef {import("./types.js").UiTone} UiTone
 *
 * @typedef {{
 *   mode: "dark" | "light",
 *   canvas: string, panel: string, card: string, hover: string, pressed: string,
 *   codeBg: string, userBubble: string, border: string, borderStrong: string,
 *   text: string, muted: string, accent: string, accentSoft: string, accentHover: string,
 *   accentInk: string, successFg: string, successBg: string, warningFg: string,
 *   warningBg: string, dangerFg: string, dangerBg: string, radius: number,
 * }} Palette
 */

/** @type {Palette} */
export const DARK = {
  mode: "dark",
  canvas: "#09090B",
  panel: "#0E0F12",
  card: "#141519",
  hover: "#1C1E24",
  pressed: "#24272F",
  codeBg: "#0C0D10",
  userBubble: "#1B1D23",
  border: "#22242B",
  borderStrong: "#343742",
  text: "#F4F5F7",
  muted: "#9498A4",
  accent: "#5B76FF",
  accentSoft: "rgba(91, 118, 255, 0.141)",
  accentHover: "#6F88FF",
  accentInk: "#FFFFFF",
  successFg: "#34D399",
  successBg: "rgba(16, 185, 129, 0.118)",
  warningFg: "#FBBF24",
  warningBg: "rgba(245, 158, 11, 0.118)",
  dangerFg: "#F87171",
  dangerBg: "rgba(239, 68, 68, 0.133)",
  radius: 10,
};

/** @type {Palette} */
export const LIGHT = {
  mode: "light",
  canvas: "#FAFAFB",
  panel: "#F4F4F6",
  card: "#FFFFFF",
  hover: "#ECECEF",
  pressed: "#E2E2E8",
  codeBg: "#F2F2F5",
  userBubble: "#EBEBF0",
  border: "#E4E4E8",
  borderStrong: "#CFCFD8",
  text: "#18181B",
  muted: "#6E6E78",
  accent: "#3B5BDB",
  accentSoft: "rgba(59, 91, 219, 0.102)",
  accentHover: "#4C6EF5",
  accentInk: "#FFFFFF",
  successFg: "#059669",
  successBg: "rgba(16, 185, 129, 0.094)",
  warningFg: "#D97706",
  warningBg: "rgba(245, 158, 11, 0.094)",
  dangerFg: "#DC2626",
  dangerBg: "rgba(239, 68, 68, 0.102)",
  radius: 10,
};

/**
 * @param {string | null | undefined} raw
 * @returns {string | null}
 */
export function parseHexColor(raw) {
  if (typeof raw !== "string") return null;
  const trimmed = raw.trim();
  return /^#[0-9a-fA-F]{6}$/.test(trimmed) ? trimmed.toUpperCase() : null;
}

/**
 * @param {string} hex
 * @returns {[number, number, number]}
 */
function hexToRgb(hex) {
  const value = Number.parseInt(hex.slice(1), 16);
  return [(value >> 16) & 255, (value >> 8) & 255, value & 255];
}

/**
 * @param {string} hex
 * @param {number} alpha
 * @returns {string}
 */
export function withAlpha(hex, alpha) {
  const [r, g, b] = hexToRgb(hex);
  return `rgba(${r}, ${g}, ${b}, ${alpha})`;
}

/**
 * @param {string} hex
 * @param {number} delta
 * @returns {string}
 */
export function shiftLightness(hex, delta) {
  const [r, g, b] = hexToRgb(hex).map((c) => c / 255);
  const max = Math.max(r, g, b);
  const min = Math.min(r, g, b);
  const l = (max + min) / 2;
  const d = max - min;
  let hue = 0;
  let sat = 0;
  if (d !== 0) {
    sat = l > 0.5 ? d / (2 - max - min) : d / (max + min);
    if (max === r) hue = (g - b) / d + (g < b ? 6 : 0);
    else if (max === g) hue = (b - r) / d + 2;
    else hue = (r - g) / d + 4;
    hue /= 6;
  }
  const nl = Math.min(1, Math.max(0, l + delta));
  const q = nl < 0.5 ? nl * (1 + sat) : nl + sat - nl * sat;
  const p = 2 * nl - q;
  /** @param {number} t */
  const channel = (t) => {
    const tt = t < 0 ? t + 1 : t > 1 ? t - 1 : t;
    if (tt < 1 / 6) return p + (q - p) * 6 * tt;
    if (tt < 1 / 2) return q;
    if (tt < 2 / 3) return p + (q - p) * (2 / 3 - tt) * 6;
    return p;
  };
  const out = sat === 0 ? [nl, nl, nl] : [channel(hue + 1 / 3), channel(hue), channel(hue - 1 / 3)];
  return `#${out
    .map((c) => Math.round(c * 255).toString(16).padStart(2, "0"))
    .join("")
    .toUpperCase()}`;
}

/**
 * @param {string | null | undefined} mode
 * @returns {"dark" | "light" | null}
 */
function parseMode(mode) {
  const value = typeof mode === "string" ? mode.trim().toLowerCase() : "";
  return value === "light" || value === "dark" ? value : null;
}

/**
 * @param {ThemePatch | null | undefined} patch
 * @param {Palette} [base]
 * @returns {Palette}
 */
export function applyThemePatch(patch, base = DARK) {
  const p = patch ?? {};
  const mode = parseMode(p.mode);
  const out = { ...(mode === "light" ? LIGHT : mode === "dark" ? DARK : base) };
  const isLight = mode === "light";
  out.canvas = parseHexColor(p.canvas) ?? out.canvas;
  out.card = parseHexColor(p.surface) ?? out.card;
  out.panel = parseHexColor(p.panel) ?? out.panel;
  const hover = parseHexColor(p.hover);
  if (hover) {
    out.hover = hover;
    out.pressed = shiftLightness(hover, isLight ? -0.04 : 0.04);
  }
  out.codeBg = parseHexColor(p.code_bg) ?? out.codeBg;
  out.userBubble = parseHexColor(p.user_bubble) ?? out.userBubble;
  const border = parseHexColor(p.border);
  if (border) {
    out.border = border;
    out.borderStrong = shiftLightness(border, isLight ? -0.08 : 0.08);
  }
  out.text = parseHexColor(p.text) ?? out.text;
  out.muted = parseHexColor(p.muted) ?? out.muted;
  const accent = parseHexColor(p.accent);
  if (accent) {
    out.accent = accent;
    out.accentSoft = withAlpha(accent, 0.14);
    out.accentHover = shiftLightness(accent, 0.05);
  }
  for (const [key, fg, bg] of /** @type {const} */ ([
    ["success", "successFg", "successBg"],
    ["warning", "warningFg", "warningBg"],
    ["danger", "dangerFg", "dangerBg"],
  ])) {
    const color = parseHexColor(p[key]);
    if (color) {
      out[fg] = color;
      out[bg] = withAlpha(color, 0.14);
    }
  }
  if (typeof p.radius === "number" && Number.isFinite(p.radius)) out.radius = p.radius;
  return out;
}

/**
 * @param {Palette} palette
 * @returns {Record<string, string>}
 */
export function paletteToCssVars(palette) {
  return {
    "--nacho-canvas": palette.canvas,
    "--nacho-panel": palette.panel,
    "--nacho-card": palette.card,
    "--nacho-hover": palette.hover,
    "--nacho-pressed": palette.pressed,
    "--nacho-code-bg": palette.codeBg,
    "--nacho-user-bubble": palette.userBubble,
    "--nacho-border": palette.border,
    "--nacho-border-strong": palette.borderStrong,
    "--nacho-text": palette.text,
    "--nacho-muted": palette.muted,
    "--nacho-accent": palette.accent,
    "--nacho-accent-soft": palette.accentSoft,
    "--nacho-accent-hover": palette.accentHover,
    "--nacho-accent-ink": palette.accentInk,
    "--nacho-success": palette.successFg,
    "--nacho-success-bg": palette.successBg,
    "--nacho-warning": palette.warningFg,
    "--nacho-warning-bg": palette.warningBg,
    "--nacho-danger": palette.dangerFg,
    "--nacho-danger-bg": palette.dangerBg,
    "--nacho-radius": `${palette.radius}px`,
  };
}

/**
 * @param {Document} doc
 * @param {Palette} palette
 */
export function applyTheme(doc, palette) {
  const root = doc.documentElement;
  for (const [name, value] of Object.entries(paletteToCssVars(palette))) {
    root.style.setProperty(name, value);
  }
  root.style.setProperty("color-scheme", palette.mode);
  root.dataset.theme = palette.mode;
  let meta = doc.querySelector('meta[name="theme-color"]');
  if (!meta) {
    meta = doc.createElement("meta");
    meta.setAttribute("name", "theme-color");
    doc.head.appendChild(meta);
  }
  meta.setAttribute("content", palette.canvas);
}

/**
 * @param {UiTone | undefined} tone
 * @returns {string}
 */
export function toneFg(tone) {
  switch (tone) {
    case "accent":
      return "var(--nacho-accent)";
    case "muted":
      return "var(--nacho-muted)";
    case "success":
      return "var(--nacho-success)";
    case "warning":
      return "var(--nacho-warning)";
    case "danger":
      return "var(--nacho-danger)";
    default:
      return "var(--nacho-text)";
  }
}

/**
 * @param {UiTone | undefined} tone
 * @returns {string}
 */
export function toneDot(tone) {
  return tone === "default" || tone === "muted" || tone === undefined ? "var(--nacho-muted)" : toneFg(tone);
}

/**
 * @param {UiTone | undefined} tone
 * @returns {{ fg: string, bg: string }}
 */
export function toneBadge(tone) {
  switch (tone) {
    case "accent":
      return { fg: "var(--nacho-accent)", bg: "var(--nacho-accent-soft)" };
    case "muted":
      return { fg: "var(--nacho-muted)", bg: "var(--nacho-panel)" };
    case "success":
      return { fg: "var(--nacho-success)", bg: "var(--nacho-success-bg)" };
    case "warning":
      return { fg: "var(--nacho-warning)", bg: "var(--nacho-warning-bg)" };
    case "danger":
      return { fg: "var(--nacho-danger)", bg: "var(--nacho-danger-bg)" };
    default:
      return { fg: "var(--nacho-text)", bg: "var(--nacho-card)" };
  }
}

/**
 * @param {UiTone | undefined} tone
 * @returns {{ bg: string, border: string, title: string }}
 */
export function toneCard(tone) {
  switch (tone) {
    case "accent":
      return { bg: "var(--nacho-accent-soft)", border: "var(--nacho-accent)", title: "var(--nacho-accent)" };
    case "muted":
      return { bg: "var(--nacho-card)", border: "var(--nacho-border)", title: "var(--nacho-muted)" };
    case "success":
      return { bg: "var(--nacho-success-bg)", border: "var(--nacho-success)", title: "var(--nacho-success)" };
    case "warning":
      return { bg: "var(--nacho-warning-bg)", border: "var(--nacho-warning)", title: "var(--nacho-warning)" };
    case "danger":
      return { bg: "var(--nacho-danger-bg)", border: "var(--nacho-danger)", title: "var(--nacho-danger)" };
    default:
      return { bg: "var(--nacho-panel)", border: "var(--nacho-border)", title: "var(--nacho-text)" };
  }
}
