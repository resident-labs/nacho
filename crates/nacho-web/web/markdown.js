import { h } from "./render/h.js";
import { icon } from "./icons.js";

/**
 * @typedef {import("./render/h.js").VChild} VChild
 * @typedef {"left" | "center" | "right" | null} CellAlign
 *
 * @typedef {{ type: "heading", level: number, text: string }
 *   | { type: "paragraph", text: string }
 *   | { type: "code", lang: string, text: string }
 *   | { type: "list", ordered: boolean, start: number, items: ListItem[] }
 *   | { type: "quote", blocks: Block[] }
 *   | { type: "table", align: CellAlign[], header: string[], rows: string[][] }
 *   | { type: "hr" }} Block
 *
 * @typedef {{ task: boolean | null, blocks: Block[] }} ListItem
 *
 * @typedef {{ type: "text", text: string }
 *   | { type: "code", text: string }
 *   | { type: "strong" | "em" | "del", children: Inline[] }
 *   | { type: "link", href: string, children: Inline[] }
 *   | { type: "image", src: string, alt: string }
 *   | { type: "br" }} Inline
 */

const FENCE = /^ {0,3}(`{3,}|~{3,})\s*([^\s`]*)[^`]*$/;
const HEADING = /^ {0,3}(#{1,6})(?:[ \t]+(.*?))?(?:[ \t]+#+)?[ \t]*$/;
const RULE = /^ {0,3}([-*_])(?:[ \t]*\1){2,}[ \t]*$/;
const QUOTE = /^ {0,3}> ?(.*)$/;
const LIST_ITEM = /^( {0,3})([-*+]|\d{1,9}[.)])([ \t]+(.*)|[ \t]*)$/;
const TABLE_SEPARATOR = /^\s*\|?\s*:?-{1,}:?\s*(\|\s*:?-{1,}:?\s*)*\|?\s*$/;
const INDENTED_CODE = /^(?: {4}|\t)(.*)$/;

const SAFE_LINK = /^(https?:|mailto:)/i;
const SAFE_IMAGE = /^(https?:|data:image\/(png|jpe?g|gif|webp);base64,)/i;

/**
 * @param {string} line
 * @returns {boolean}
 */
function isBlank(line) {
  return line.trim() === "";
}

/**
 * @param {string} line
 * @returns {boolean}
 */
function startsBlock(line) {
  if (FENCE.test(line) || HEADING.test(line) || RULE.test(line) || QUOTE.test(line)) return true;
  const item = LIST_ITEM.exec(line);
  return item !== null && item[4] !== undefined && item[4].trim() !== "" && (!/^\d/.test(item[2]) || item[2].startsWith("1"));
}

/**
 * @param {string} line
 * @returns {string[]}
 */
function splitRow(line) {
  let body = line.trim();
  if (body.startsWith("|")) body = body.slice(1);
  if (body.endsWith("|") && !body.endsWith("\\|")) body = body.slice(0, -1);
  /** @type {string[]} */
  const cells = [];
  let current = "";
  for (let i = 0; i < body.length; i += 1) {
    const ch = body[i];
    if (ch === "\\" && body[i + 1] === "|") {
      current += "|";
      i += 1;
    } else if (ch === "|") {
      cells.push(current.trim());
      current = "";
    } else {
      current += ch;
    }
  }
  cells.push(current.trim());
  return cells;
}

/**
 * @param {string} line
 * @returns {number}
 */
function indentOf(line) {
  let width = 0;
  for (const ch of line) {
    if (ch === " ") width += 1;
    else if (ch === "\t") width += 4 - (width % 4);
    else break;
  }
  return width;
}

/**
 * @param {string} line
 * @param {number} columns
 * @returns {string}
 */
function stripIndent(line, columns) {
  let width = 0;
  let index = 0;
  while (index < line.length && width < columns) {
    const ch = line[index];
    if (ch === " ") width += 1;
    else if (ch === "\t") width += 4 - (width % 4);
    else break;
    index += 1;
  }
  return line.slice(index);
}

/**
 * @param {string[]} lines
 * @param {number} start
 * @returns {{ block: Block, next: number }}
 */
function parseList(lines, start) {
  const first = LIST_ITEM.exec(lines[start]);
  if (!first) return { block: { type: "paragraph", text: lines[start] }, next: start + 1 };
  const ordered = /^\d/.test(first[2]);
  const delimiter = first[2].slice(-1);
  /** @type {ListItem[]} */
  const items = [];
  let index = start;
  while (index < lines.length) {
    const match = LIST_ITEM.exec(lines[index]);
    if (!match || /^\d/.test(match[2]) !== ordered || match[2].slice(-1) !== delimiter) break;
    const markerWidth = match[1].length + match[2].length;
    const gap = match[3].length - (match[4] ?? "").length;
    const contentColumn = markerWidth + (match[4] === undefined || gap > 4 ? 1 : gap);
    const itemLines = [match[4] ?? ""];
    index += 1;
    while (index < lines.length) {
      const line = lines[index];
      if (isBlank(line)) {
        const nextLine = lines.slice(index + 1).find((candidate) => !isBlank(candidate));
        if (nextLine === undefined || indentOf(nextLine) < contentColumn) break;
        itemLines.push("");
        index += 1;
        continue;
      }
      if (indentOf(line) >= contentColumn) {
        itemLines.push(stripIndent(line, contentColumn));
        index += 1;
        continue;
      }
      const previous = itemLines[itemLines.length - 1];
      if (!isBlank(previous) && !startsBlock(line) && !LIST_ITEM.test(line)) {
        itemLines.push(line.trim());
        index += 1;
        continue;
      }
      break;
    }
    let task = null;
    const taskMatch = /^\[([ xX])\][ \t]+/.exec(itemLines[0]);
    if (taskMatch) {
      task = taskMatch[1] !== " ";
      itemLines[0] = itemLines[0].slice(taskMatch[0].length);
    }
    items.push({ task, blocks: parseBlocks(itemLines) });
    while (index < lines.length && isBlank(lines[index])) {
      const nextLine = lines.slice(index).find((candidate) => !isBlank(candidate));
      const nextMatch = nextLine === undefined ? null : LIST_ITEM.exec(nextLine);
      if (!nextMatch || /^\d/.test(nextMatch[2]) !== ordered) break;
      index += 1;
    }
  }
  const startNumber = ordered ? Number.parseInt(first[2], 10) : 1;
  return { block: { type: "list", ordered, start: startNumber, items }, next: index };
}

/**
 * @param {string[]} lines
 * @returns {Block[]}
 */
export function parseBlocks(lines) {
  /** @type {Block[]} */
  const blocks = [];
  let index = 0;
  while (index < lines.length) {
    const line = lines[index];
    if (isBlank(line)) {
      index += 1;
      continue;
    }
    const fence = FENCE.exec(line);
    if (fence) {
      const marker = fence[1];
      const indent = indentOf(line);
      const body = [];
      index += 1;
      while (index < lines.length) {
        const candidate = lines[index].trim();
        if (candidate.startsWith(marker[0].repeat(marker.length)) && candidate.replace(new RegExp(`\\${marker[0]}`, "g"), "") === "") {
          index += 1;
          break;
        }
        body.push(stripIndent(lines[index], indent));
        index += 1;
      }
      blocks.push({ type: "code", lang: fence[2] ?? "", text: body.join("\n") });
      continue;
    }
    const heading = HEADING.exec(line);
    if (heading) {
      blocks.push({ type: "heading", level: heading[1].length, text: heading[2] ?? "" });
      index += 1;
      continue;
    }
    if (RULE.test(line)) {
      blocks.push({ type: "hr" });
      index += 1;
      continue;
    }
    if (QUOTE.test(line)) {
      const body = [];
      while (index < lines.length && !isBlank(lines[index])) {
        const match = QUOTE.exec(lines[index]);
        body.push(match ? match[1] : lines[index]);
        index += 1;
      }
      blocks.push({ type: "quote", blocks: parseBlocks(body) });
      continue;
    }
    if (LIST_ITEM.test(line)) {
      const { block, next } = parseList(lines, index);
      blocks.push(block);
      index = next;
      continue;
    }
    if (line.includes("|") && index + 1 < lines.length && TABLE_SEPARATOR.test(lines[index + 1]) && lines[index + 1].includes("-")) {
      const header = splitRow(line);
      const align = splitRow(lines[index + 1]).map((cell) => {
        const left = cell.startsWith(":");
        const right = cell.endsWith(":");
        return left && right ? "center" : right ? "right" : left ? "left" : null;
      });
      index += 2;
      /** @type {string[][]} */
      const rows = [];
      while (index < lines.length && !isBlank(lines[index]) && lines[index].includes("|")) {
        rows.push(splitRow(lines[index]));
        index += 1;
      }
      blocks.push({ type: "table", align, header, rows });
      continue;
    }
    const indented = INDENTED_CODE.exec(line);
    if (indented) {
      const body = [];
      while (index < lines.length && (INDENTED_CODE.test(lines[index]) || isBlank(lines[index]))) {
        body.push(stripIndent(lines[index], 4));
        index += 1;
      }
      while (body.length > 0 && isBlank(body[body.length - 1])) body.pop();
      blocks.push({ type: "code", lang: "", text: body.join("\n") });
      continue;
    }
    const paragraph = [line];
    index += 1;
    while (index < lines.length && !isBlank(lines[index]) && !startsBlock(lines[index])) {
      paragraph.push(lines[index]);
      index += 1;
    }
    blocks.push({ type: "paragraph", text: paragraph.map((part) => part.replace(/^[ \t]+/, "")).join("\n") });
  }
  return blocks;
}

/** @type {Map<string, Block[]>} */
const parseCache = new Map();

/**
 * @param {string} source
 * @returns {Block[]}
 */
export function parseMarkdown(source) {
  const cached = parseCache.get(source);
  if (cached) {
    parseCache.delete(source);
    parseCache.set(source, cached);
    return cached;
  }
  const blocks = parseBlocks(source.replace(/\r\n?/g, "\n").split("\n"));
  parseCache.set(source, blocks);
  if (parseCache.size > 256) {
    const oldest = parseCache.keys().next().value;
    if (oldest !== undefined) parseCache.delete(oldest);
  }
  return blocks;
}

/**
 * @param {string} text
 * @param {number} from
 * @param {string} delimiter
 * @returns {number}
 */
function findClosing(text, from, delimiter) {
  let index = from;
  while (index < text.length) {
    const found = text.indexOf(delimiter, index);
    if (found < 0) return -1;
    if (text[found - 1] === "\\") {
      index = found + 1;
      continue;
    }
    if (found > from && !/\s/.test(text[found - 1])) return found;
    index = found + 1;
  }
  return -1;
}

/**
 * @param {string} text
 * @param {number} open
 * @returns {number}
 */
function matchBracket(text, open) {
  let depth = 0;
  for (let i = open; i < text.length; i += 1) {
    const ch = text[i];
    if (ch === "\\") {
      i += 1;
    } else if (ch === "`") {
      const end = text.indexOf("`", i + 1);
      if (end > 0) i = end;
    } else if (ch === "[") {
      depth += 1;
    } else if (ch === "]") {
      depth -= 1;
      if (depth === 0) return i;
    }
  }
  return -1;
}

/**
 * @param {string} text
 * @param {number} open
 * @returns {{ url: string, end: number } | null}
 */
function parseDestination(text, open) {
  if (text[open] !== "(") return null;
  let depth = 0;
  for (let i = open; i < text.length; i += 1) {
    const ch = text[i];
    if (ch === "\\") i += 1;
    else if (ch === "(") depth += 1;
    else if (ch === ")") {
      depth -= 1;
      if (depth === 0) {
        const inner = text.slice(open + 1, i).trim();
        const url = inner.replace(/\s+("[^"]*"|'[^']*'|\([^)]*\))$/, "").replace(/^<(.*)>$/, "$1");
        return { url, end: i + 1 };
      }
    }
  }
  return null;
}

/**
 * @param {string} raw
 * @returns {string}
 */
function trimUrlTail(raw) {
  let url = raw.replace(/[.,;:!?*_~'"]+$/, "");
  while (url.endsWith(")") && (url.match(/\(/g) ?? []).length < (url.match(/\)/g) ?? []).length) {
    url = url.slice(0, -1);
  }
  return url;
}

/**
 * @param {Inline[]} out
 * @param {string} text
 */
function pushText(out, text) {
  if (text === "") return;
  const last = out[out.length - 1];
  if (last && last.type === "text") last.text += text;
  else out.push({ type: "text", text });
}

/**
 * @param {string} text
 * @returns {Inline[]}
 */
export function parseInline(text) {
  /** @type {Inline[]} */
  const out = [];
  let i = 0;
  while (i < text.length) {
    const ch = text[i];
    const rest = text.slice(i);
    if (ch === "\\" && i + 1 < text.length) {
      if (text[i + 1] === "\n") {
        out.push({ type: "br" });
        i += 2;
        continue;
      }
      if (/[!-/:-@[-`{-~]/.test(text[i + 1])) {
        pushText(out, text[i + 1]);
        i += 2;
        continue;
      }
    }
    if (ch === "\n") {
      const before = text.slice(0, i);
      const hard = / {2,}$/.test(before);
      const last = out[out.length - 1];
      if (last && last.type === "text") last.text = last.text.replace(/[ \t]+$/, "");
      if (hard) out.push({ type: "br" });
      else pushText(out, " ");
      i += 1;
      continue;
    }
    if (ch === "`") {
      const run = /^`+/.exec(rest)?.[0] ?? "`";
      const close = text.indexOf(run, i + run.length);
      if (close > 0) {
        let code = text.slice(i + run.length, close).replace(/\n/g, " ");
        if (code.startsWith(" ") && code.endsWith(" ") && code.trim() !== "") code = code.slice(1, -1);
        out.push({ type: "code", text: code });
        i = close + run.length;
        continue;
      }
      pushText(out, run);
      i += run.length;
      continue;
    }
    if (ch === "!" && text[i + 1] === "[") {
      const close = matchBracket(text, i + 1);
      const dest = close > 0 ? parseDestination(text, close + 1) : null;
      if (dest) {
        const alt = text.slice(i + 2, close);
        if (SAFE_IMAGE.test(dest.url)) out.push({ type: "image", src: dest.url, alt });
        else pushText(out, alt);
        i = dest.end;
        continue;
      }
    }
    if (ch === "[") {
      const close = matchBracket(text, i);
      const dest = close > 0 ? parseDestination(text, close + 1) : null;
      if (dest) {
        const children = parseInline(text.slice(i + 1, close));
        if (SAFE_LINK.test(dest.url)) out.push({ type: "link", href: dest.url, children });
        else out.push(...children);
        i = dest.end;
        continue;
      }
    }
    if (ch === "<") {
      const auto = /^<((?:https?:\/\/|mailto:)[^\s<>]+)>/i.exec(rest);
      if (auto) {
        out.push({ type: "link", href: auto[1], children: [{ type: "text", text: auto[1].replace(/^mailto:/i, "") }] });
        i += auto[0].length;
        continue;
      }
    }
    if ((ch === "h" || ch === "H") && (i === 0 || /[\s(*_~]/.test(text[i - 1]))) {
      const bare = /^https?:\/\/[^\s<]+/i.exec(rest);
      if (bare) {
        const url = trimUrlTail(bare[0]);
        out.push({ type: "link", href: url, children: [{ type: "text", text: url }] });
        i += url.length;
        continue;
      }
    }
    if (rest.startsWith("~~")) {
      const close = findClosing(text, i + 2, "~~");
      if (close > i + 2) {
        out.push({ type: "del", children: parseInline(text.slice(i + 2, close)) });
        i = close + 2;
        continue;
      }
    }
    if ((rest.startsWith("**") || rest.startsWith("__")) && !/\s/.test(text[i + 2] ?? " ")) {
      const marker = rest.slice(0, 2);
      const close = findClosing(text, i + 2, marker);
      const intraword = marker === "__" && (/\w/.test(text[i - 1] ?? "") || /\w/.test(text[close + 2] ?? ""));
      if (close > i + 2 && !intraword) {
        out.push({ type: "strong", children: parseInline(text.slice(i + 2, close)) });
        i = close + 2;
        continue;
      }
    }
    if ((ch === "*" || ch === "_") && !/\s/.test(text[i + 1] ?? " ")) {
      const intrawordOpen = ch === "_" && /\w/.test(text[i - 1] ?? "");
      let close = intrawordOpen ? -1 : findClosing(text, i + 1, ch);
      while (close > 0 && text[close + 1] === ch) close = findClosing(text, close + 2, ch);
      const intrawordClose = ch === "_" && close > 0 && /\w/.test(text[close + 1] ?? "");
      if (close > i + 1 && !intrawordClose) {
        out.push({ type: "em", children: parseInline(text.slice(i + 1, close)) });
        i = close + 1;
        continue;
      }
    }
    pushText(out, ch);
    i += 1;
  }
  return out;
}

/**
 * @param {Inline[]} inlines
 * @returns {VChild[]}
 */
function renderInlines(inlines) {
  return inlines.map((node) => {
    switch (node.type) {
      case "text":
        return node.text;
      case "code":
        return h("code", { class: "n-md-code" }, node.text);
      case "strong":
        return h("strong", null, renderInlines(node.children));
      case "em":
        return h("em", null, renderInlines(node.children));
      case "del":
        return h("del", null, renderInlines(node.children));
      case "link":
        return h("a", { class: "n-link", href: node.href, target: "_blank", rel: "noopener noreferrer" }, renderInlines(node.children));
      case "image":
        return h("img", { class: "n-md-img", src: node.src, alt: node.alt, loading: "lazy", decoding: "async" });
      case "br":
        return h("br", null);
    }
  });
}

/**
 * @typedef {{ copy: (text: string) => void }} MarkdownOptions
 */

/**
 * @param {Block} block
 * @param {MarkdownOptions} options
 * @returns {VChild}
 */
function renderBlock(block, options) {
  switch (block.type) {
    case "heading":
      return h(`h${block.level}`, { class: `n-md-h n-md-h${Math.min(block.level, 4)}` }, renderInlines(parseInline(block.text)));
    case "paragraph":
      return h("p", { class: "n-md-p" }, renderInlines(parseInline(block.text)));
    case "code":
      return codeBlock(block.text, block.lang, options.copy);
    case "hr":
      return h("hr", { class: "n-md-hr" });
    case "quote":
      return h("blockquote", { class: "n-md-quote" }, block.blocks.map((child) => renderBlock(child, options)));
    case "list":
      return h(
        block.ordered ? "ol" : "ul",
        { class: "n-md-list", start: block.ordered && block.start !== 1 ? block.start : undefined },
        block.items.map((item) =>
          h("li", { class: item.task === null ? undefined : "n-md-task" }, [
            item.task === null
              ? null
              : h("input", { type: "checkbox", checked: item.task, disabled: true, tabindex: "-1", "aria-hidden": "true" }),
            item.blocks.map((child) => renderBlock(child, options)),
          ]),
        ),
      );
    case "table":
      return h("div", { class: "n-md-table-wrap" }, [
        h("table", { class: "n-md-table" }, [
          h("thead", null, h("tr", null, block.header.map((cell, i) => h("th", { style: { "text-align": block.align[i] ?? undefined } }, renderInlines(parseInline(cell)))))),
          h(
            "tbody",
            null,
            block.rows.map((row) =>
              h(
                "tr",
                null,
                block.header.map((_, i) => h("td", { style: { "text-align": block.align[i] ?? undefined } }, renderInlines(parseInline(row[i] ?? "")))),
              ),
            ),
          ),
        ]),
      ]);
  }
}

/**
 * @param {string} text
 * @param {string} lang
 * @param {(text: string) => void} copy
 * @returns {import("./render/h.js").VElement}
 */
export function codeBlock(text, lang, copy) {
  return h("div", { class: "n-code" }, [
    h("div", { class: "n-code-head" }, [
      h("span", { class: "n-code-lang" }, lang),
      h(
        "button",
        {
          type: "button",
          class: "n-code-copy",
          title: "Copy code",
          "aria-label": "Copy code",
          on: {
            click: (/** @type {MouseEvent} */ event) => {
              copy(text);
              const button = /** @type {HTMLElement} */ (event.currentTarget);
              button.classList.add("is-copied");
              setTimeout(() => button.classList.remove("is-copied"), 1400);
            },
          },
        },
        [icon("copy", 13, { class: "n-copy-idle" }), icon("check", 13, { class: "n-copy-done" })],
      ),
    ]),
    h("pre", { class: "n-code-body" }, h("code", null, text)),
  ]);
}

/**
 * @param {string} source
 * @param {MarkdownOptions} options
 * @returns {VChild[]}
 */
export function renderMarkdown(source, options) {
  return parseMarkdown(source).map((block) => renderBlock(block, options));
}
