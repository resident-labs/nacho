import { objectPayload } from "./controls.js";

/**
 * @typedef {import("../types.js").DropdownNode} DropdownNode
 * @typedef {import("../types.js").DropdownItem} DropdownItem
 * @typedef {import("../types.js").UiActionReq} UiActionReq
 * @typedef {{ value: string, req: UiActionReq }} CustomOption
 */

/** @param {string} ch */
function isWordChar(ch) {
  return /[\p{L}\p{N}]/u.test(ch);
}

/**
 * @param {number} tier
 * @param {number} gap
 * @param {number} start
 * @param {number} fieldBonus
 * @returns {number}
 */
function composeScore(tier, gap, start, fieldBonus) {
  return tier * 100_000_000 - Math.min(gap, 999) * 10_000 - Math.min(start, 999) * 10 + fieldBonus;
}

/**
 * @param {string[]} token
 * @param {string[]} field
 * @returns {[number, number] | null}
 */
function findContiguousMatch(token, field) {
  /** @type {number | null} */
  let firstPlain = null;
  const limit = field.length - token.length;
  for (let start = 0; start <= limit; start += 1) {
    let ok = true;
    for (let i = 0; i < token.length; i += 1) {
      if (field[start + i] !== token[i]) {
        ok = false;
        break;
      }
    }
    if (!ok) continue;
    if (start > 0 && !isWordChar(field[start - 1])) return [3, start];
    if (firstPlain === null) firstPlain = start;
  }
  return firstPlain !== null ? [2, firstPlain] : null;
}

/**
 * @param {string[]} token
 * @param {string[]} field
 * @param {number} from
 * @returns {number | null}
 */
function matchForward(token, field, from) {
  let ti = 0;
  for (let fi = from; fi < field.length; fi += 1) {
    if (field[fi] === token[ti]) {
      ti += 1;
      if (ti === token.length) return fi;
    }
  }
  return null;
}

/**
 * @param {string[]} token
 * @param {string[]} field
 * @param {number} end
 * @returns {number}
 */
function matchBackward(token, field, end) {
  let ti = token.length;
  for (let fi = end; fi >= 0; fi -= 1) {
    if (field[fi] === token[ti - 1]) {
      ti -= 1;
      if (ti === 0) return fi;
    }
  }
  return 0;
}

/**
 * @param {string[]} token
 * @param {string[]} field
 * @returns {[number, number] | null}
 */
function findBestSubsequence(token, field) {
  /** @type {[number, number] | null} */
  let best = null;
  let searchFrom = 0;
  while (true) {
    const end = matchForward(token, field, searchFrom);
    if (end === null) break;
    const start = matchBackward(token, field, end);
    const span = end - start + 1;
    if (best === null || span < best[1]) best = [start, span];
    searchFrom = start + 1;
  }
  return best;
}

/**
 * @param {string[]} token
 * @param {string[]} field
 * @param {number} fieldBonus
 * @returns {number | null}
 */
function scoreField(token, field, fieldBonus) {
  if (token.length === 0 || field.length < token.length) return null;
  let exact = field.length === token.length;
  let prefix = true;
  for (let i = 0; i < token.length; i += 1) {
    if (field[i] !== token[i]) {
      exact = false;
      prefix = false;
      break;
    }
  }
  if (exact) return composeScore(5, 0, 0, fieldBonus);
  if (prefix) return composeScore(4, 0, 0, fieldBonus);
  const contiguous = findContiguousMatch(token, field);
  if (contiguous !== null) return composeScore(contiguous[0], 0, contiguous[1], fieldBonus);
  const subseq = findBestSubsequence(token, field);
  if (subseq === null) return null;
  return composeScore(1, subseq[1] - token.length, subseq[0], fieldBonus);
}

/**
 * @param {DropdownItem} item
 * @param {string[][]} tokens
 * @returns {number | null}
 */
function scoreItemTokens(item, tokens) {
  const raw = [item.label, item.value ?? "", item.subtitle ?? "", item.badge ?? "", item.group ?? ""];
  /** @type {Array<[number, string[]]>} */
  const fields = [];
  for (let idx = 0; idx < raw.length; idx += 1) {
    if (raw[idx] !== "") fields.push([5 - idx, Array.from(raw[idx].toLowerCase())]);
  }
  let total = 0;
  for (const token of tokens) {
    /** @type {number | null} */
    let best = null;
    for (const [bonus, chars] of fields) {
      const score = scoreField(token, chars, bonus);
      if (score !== null && (best === null || score > best)) best = score;
    }
    if (best === null) return null;
    total += best;
  }
  return total;
}

/**
 * @param {DropdownItem[]} items
 * @param {string} query
 * @param {string | null} selectedGroup
 * @param {boolean} hasPinnable
 * @returns {DropdownItem[]}
 */
export function filterItems(items, query, selectedGroup, hasPinnable) {
  const tokens = query
    .trim()
    .toLowerCase()
    .split(/\s+/)
    .filter(Boolean)
    .map((tok) => Array.from(tok));
  if (tokens.length === 0) {
    return items.filter((item) => {
      if (selectedGroup !== null && item.group !== selectedGroup) return false;
      return selectedGroup === null && hasPinnable ? item.pin?.pinned === true : true;
    });
  }
  /** @type {Array<{ item: DropdownItem, score: number }>} */
  const scored = [];
  for (const item of items) {
    if (selectedGroup !== null && item.group !== selectedGroup) continue;
    const score = scoreItemTokens(item, tokens);
    if (score !== null) scored.push({ item, score });
  }
  scored.sort((a, b) => b.score - a.score);
  return scored.map((entry) => entry.item);
}

/**
 * @param {DropdownItem[]} items
 * @param {string} queryLower
 * @returns {boolean}
 */
function hasExactMatch(items, queryLower) {
  return items.some(
    (item) =>
      item.label.trim().toLowerCase() === queryLower ||
      (item.value ?? "").trim().toLowerCase() === queryLower ||
      (item.subtitle ?? "").trim().toLowerCase() === queryLower,
  );
}

/**
 * @param {DropdownNode} node
 * @param {string} query
 * @returns {CustomOption | null}
 */
export function customDropdownOption(node, query) {
  const target = node.custom_action;
  if (!target) return null;
  const trimmed = query.trim();
  if (trimmed === "") return null;
  const items = node.items ?? [];
  if (hasExactMatch(items, trimmed.toLowerCase())) return null;
  const payload = { ...objectPayload(target.payload), value: trimmed };
  return {
    value: trimmed,
    req: {
      surface_id: node.id,
      plugin_id: target.plugin_id ?? "",
      service: target.service,
      action_id: target.action_id,
      payload,
    },
  };
}
