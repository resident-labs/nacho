/**
 * @typedef {import("./types.js").UiKeybinding} UiKeybinding
 * @typedef {{ key: string, primary: boolean, ctrl: boolean, alt: boolean, shift: boolean, meta: boolean }} ParsedChord
 * @typedef {{ key: string, ctrlKey: boolean, altKey: boolean, shiftKey: boolean, metaKey: boolean }} KeyLike
 */

/** @type {Record<string, string>} */
const KEY_ALIASES = {
  esc: "escape",
  return: "enter",
  spacebar: "space",
  " ": "space",
  arrowleft: "left",
  arrowright: "right",
  arrowup: "up",
  arrowdown: "down",
};

/**
 * @param {string} token
 * @returns {string}
 */
export function normalizeKey(token) {
  const lower = token.toLowerCase();
  return KEY_ALIASES[lower] ?? lower;
}

/**
 * @param {string} chord
 * @returns {ParsedChord | null}
 */
export function parseChord(chord) {
  /** @type {ParsedChord} */
  const parsed = { key: "", primary: false, ctrl: false, alt: false, shift: false, meta: false };
  const tokens = chord.split("+");
  for (let index = 0; index < tokens.length; index += 1) {
    const raw = tokens[index];
    const token = raw.trim().toLowerCase();
    if (token === "" && index === tokens.length - 1 && index > 0) {
      parsed.key = "+";
      continue;
    }
    if (token === "") continue;
    if (token === "cmd" || token === "primary" || token === "mod") parsed.primary = true;
    else if (token === "ctrl" || token === "control") parsed.ctrl = true;
    else if (token === "alt" || token === "option") parsed.alt = true;
    else if (token === "shift") parsed.shift = true;
    else if (token === "meta" || token === "super") parsed.meta = true;
    else parsed.key = normalizeKey(token);
  }
  return parsed.key === "" ? null : parsed;
}

/**
 * @param {ParsedChord} chord
 * @param {KeyLike} event
 * @param {boolean} isMac
 * @returns {boolean}
 */
export function chordMatches(chord, event, isMac) {
  if (normalizeKey(event.key) !== chord.key) return false;
  if (event.altKey !== chord.alt || event.shiftKey !== chord.shift) return false;
  if (chord.primary) {
    const primaryPressed = isMac ? event.metaKey : event.ctrlKey;
    const otherPressed = isMac ? event.ctrlKey : event.metaKey;
    const otherWanted = isMac ? chord.ctrl : chord.meta;
    return primaryPressed && otherPressed === otherWanted;
  }
  return event.ctrlKey === chord.ctrl && event.metaKey === chord.meta;
}

/**
 * @param {UiKeybinding[]} bindings
 * @param {KeyLike} event
 * @param {boolean} inputFocused
 * @param {boolean} isMac
 * @returns {UiKeybinding | undefined}
 */
export function matchKeybinding(bindings, event, inputFocused, isMac) {
  return bindings.find((binding) => {
    if (inputFocused && (binding.scope ?? "outside_inputs") === "outside_inputs") return false;
    const chord = parseChord(binding.chord);
    return chord !== null && chordMatches(chord, event, isMac);
  });
}

/**
 * @param {Element | null} element
 * @returns {boolean}
 */
export function isTextEntry(element) {
  if (!element) return false;
  const tag = element.tagName;
  if (tag === "TEXTAREA" || tag === "SELECT") return true;
  if (tag === "INPUT") {
    const type = (element.getAttribute("type") ?? "text").toLowerCase();
    return !["button", "checkbox", "radio", "submit", "reset", "range", "color", "file"].includes(type);
  }
  return /** @type {HTMLElement} */ (element).isContentEditable === true;
}
