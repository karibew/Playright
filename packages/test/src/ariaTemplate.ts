/**
 * Aria snapshot templates for `toMatchAriaSnapshot`: the YAML a Playwright test writes, parsed
 * into the template tree the page matches against.
 *
 * The template model, the key grammar (`role "name" [attr=value]`) and the error messages are
 * ported from Playwright 1.65 `packages/isomorphic/ariaSnapshot.ts` (Copyright Microsoft
 * Corporation, Apache License 2.0). Playwright reads the YAML with the `yaml` package; this SDK
 * has no runtime dependency, so it reads the subset aria templates use: block sequences, maps
 * inside sequence items, plain / single-quoted / double-quoted scalars and comments.
 */

export type AriaRegex = { pattern: string };
export type AriaTextValue = { raw: string; normalized: string };
export type AriaTemplateTextNode = { kind: 'text'; text: AriaTextValue };
export type AriaTemplateRoleNode = {
  kind: 'role';
  role: string;
  name?: AriaRegex | string;
  children?: AriaTemplateNode[];
  props?: Record<string, AriaTextValue>;
  containerMode?: 'contain' | 'equal' | 'deep-equal';
  checked?: boolean | 'mixed';
  disabled?: boolean;
  expanded?: boolean;
  active?: boolean;
  invalid?: boolean | 'grammar' | 'spelling';
  level?: number;
  pressed?: boolean | 'mixed';
  selected?: boolean;
};
export type AriaTemplateNode = AriaTemplateRoleNode | AriaTemplateTextNode;

/** Strips the common indentation and the blank lines, as Playwright does before parsing. */
export function unshiftAriaTemplate(snapshot: string): string {
  const lines = snapshot.split('\n');
  let prefix = 100;
  for (const line of lines) {
    if (!line.trim()) continue;
    const m = line.match(/^(\s*)/);
    if (m && m[1].length < prefix) prefix = m[1].length;
  }
  return lines.filter((t) => t.trim()).map((line) => line.substring(prefix)).join('\n');
}

function normalizeWhitespace(text: string): string {
  return text.replace(/[\u200b\u00ad]/g, '').replace(/[\r\n\s\t]+/g, ' ').trim();
}

function textValue(value: string): AriaTextValue {
  return { raw: value, normalized: normalizeWhitespace(value) };
}

// ---------------------------------------------------------------------------------------------
// YAML subset.

type YScalar = { kind: 'scalar'; value: string | number | boolean | null; line: number };
type YSeq = { kind: 'seq'; items: YNode[]; line: number };
type YMap = { kind: 'map'; entries: { key: YScalar; value: YNode }[]; line: number };
type YNode = YScalar | YSeq | YMap;

type Line = { indent: number; text: string; no: number };

class YamlError extends Error {}

function resolvePlain(raw: string): string | number | boolean | null {
  if (raw === '' || raw === '~' || /^(null|Null|NULL)$/.test(raw)) return null;
  if (/^(true|True|TRUE)$/.test(raw)) return true;
  if (/^(false|False|FALSE)$/.test(raw)) return false;
  if (/^[-+]?(0|[1-9][0-9]*)$/.test(raw)) return Number(raw);
  if (/^0o[0-7]+$/.test(raw)) return parseInt(raw.slice(2), 8);
  if (/^0x[0-9a-fA-F]+$/.test(raw)) return parseInt(raw.slice(2), 16);
  if (/^[-+]?(\.[0-9]+|[0-9]+(\.[0-9]*)?)([eE][-+]?[0-9]+)?$/.test(raw)) return Number(raw);
  if (/^[-+]?\.(inf|Inf|INF)$/.test(raw)) return raw.startsWith('-') ? -Infinity : Infinity;
  if (/^\.(nan|NaN|NAN)$/.test(raw)) return NaN;
  return raw;
}

const DQ_ESCAPES: Record<string, string> = {
  '0': '\0', a: '\x07', b: '\b', t: '\t', '\t': '\t', n: '\n', v: '\v', f: '\f', r: '\r', e: '\x1b',
  ' ': ' ', '"': '"', '/': '/', '\\': '\\', N: '\u0085', _: '\u00a0', L: '\u2028', P: '\u2029',
};

/**
 * Reads one scalar starting at `pos` of `text`; stops before a `: ` mapping indicator when
 * `asKey`. Returns the value and the position right after it.
 */
function readScalar(text: string, pos: number, lineNo: number, asKey: boolean): { value: YScalar; end: number } {
  const ch = text[pos];
  if (ch === '"') {
    let out = '';
    let i = pos + 1;
    for (;;) {
      if (i >= text.length) throw new YamlError(`Missing closing "quote at line ${lineNo}`);
      const c = text[i];
      if (c === '"') { i++; break; }
      if (c === '\\') {
        const n = text[i + 1];
        if (n === 'x' || n === 'u' || n === 'U') {
          const len = n === 'x' ? 2 : n === 'u' ? 4 : 8;
          const hex = text.slice(i + 2, i + 2 + len);
          if (!/^[0-9a-fA-F]+$/.test(hex) || hex.length !== len) throw new YamlError(`Invalid escape sequence at line ${lineNo}`);
          out += String.fromCodePoint(parseInt(hex, 16));
          i += 2 + len;
          continue;
        }
        if (n === undefined || !(n in DQ_ESCAPES)) throw new YamlError(`Invalid escape sequence \\${n ?? ''} at line ${lineNo}`);
        out += DQ_ESCAPES[n];
        i += 2;
        continue;
      }
      out += c;
      i++;
    }
    return { value: { kind: 'scalar', value: out, line: lineNo }, end: i };
  }
  if (ch === "'") {
    let out = '';
    let i = pos + 1;
    for (;;) {
      if (i >= text.length) throw new YamlError(`Missing closing 'quote at line ${lineNo}`);
      if (text[i] === "'") {
        if (text[i + 1] === "'") { out += "'"; i += 2; continue; }
        i++;
        break;
      }
      out += text[i++];
    }
    return { value: { kind: 'scalar', value: out, line: lineNo }, end: i };
  }
  if (ch === '[' || ch === '{') throw new YamlError(`Flow collections are not supported in aria templates (line ${lineNo})`);
  if (ch === '|' || ch === '>') throw new YamlError(`Block scalars are not supported in aria templates (line ${lineNo})`);
  if (ch === '&' || ch === '*' || ch === '!') throw new YamlError(`Anchors, aliases and tags are not supported in aria templates (line ${lineNo})`);
  // Plain scalar: up to ` #` (comment) or, for a key, `:` followed by a space or the end.
  let i = pos;
  while (i < text.length) {
    if (text[i] === '#' && i > pos && /\s/.test(text[i - 1])) break;
    if (text[i] === ':' && (i + 1 === text.length || /\s/.test(text[i + 1]))) {
      if (asKey) break;
      throw new YamlError(`Nested mappings are not allowed in compact mappings (line ${lineNo})`);
    }
    i++;
  }
  const raw = text.slice(pos, i).trimEnd();
  return { value: { kind: 'scalar', value: resolvePlain(raw), line: lineNo }, end: pos + raw.length };
}

function skipSpaces(text: string, pos: number): number {
  while (pos < text.length && (text[pos] === ' ' || text[pos] === '\t')) pos++;
  return pos;
}

function atLineEnd(text: string, pos: number): boolean {
  const p = skipSpaces(text, pos);
  return p >= text.length || text[p] === '#';
}

class YamlReader {
  private lines: Line[];
  private i = 0;

  constructor(source: string) {
    this.lines = [];
    source.split(/\r\n|\n|\r/).forEach((raw, idx) => {
      if (/\t/.test(raw.match(/^\s*/)![0])) throw new YamlError(`Tabs are not allowed as indentation (line ${idx + 1})`);
      const text = raw.trimEnd();
      const trimmed = text.trimStart();
      if (!trimmed || trimmed.startsWith('#')) return;
      this.lines.push({ indent: text.length - trimmed.length, text: trimmed, no: idx + 1 });
    });
  }

  parseDocument(): YNode | null {
    if (!this.lines.length) return null;
    const first = this.lines[0];
    let node: YNode;
    if (isSeqLine(first.text)) node = this.parseSeq(first.indent);
    else node = this.parseMapOrScalar(first.indent);
    if (this.i < this.lines.length) {
      const l = this.lines[this.i];
      throw new YamlError(`Unexpected content at line ${l.no}: ${l.text}`);
    }
    return node;
  }

  private parseSeq(indent: number): YSeq {
    const seq: YSeq = { kind: 'seq', items: [], line: this.lines[this.i].no };
    while (this.i < this.lines.length) {
      const l = this.lines[this.i];
      if (l.indent < indent) break;
      if (l.indent > indent) throw new YamlError(`Bad indentation of a sequence entry (line ${l.no})`);
      if (!isSeqLine(l.text)) break;
      const rest = l.text.slice(1);
      const contentOffset = rest.length - rest.trimStart().length + 1;
      const content = l.text.slice(contentOffset);
      const itemCol = indent + contentOffset;
      if (!content) {
        // `-` alone: the item is on the next, deeper lines (or is empty).
        this.i++;
        const next = this.lines[this.i];
        if (next && next.indent > indent) {
          seq.items.push(isSeqLine(next.text) ? this.parseSeq(next.indent) : this.parseMapOrScalar(next.indent));
        } else {
          seq.items.push({ kind: 'scalar', value: null, line: l.no });
        }
        continue;
      }
      if (isSeqLine(content)) throw new YamlError(`Nested sequences on one line are not supported in aria templates (line ${l.no})`);
      // Re-read the item as if its content started a line of its own at `itemCol`.
      this.lines[this.i] = { indent: itemCol, text: content, no: l.no };
      seq.items.push(this.parseMapOrScalar(itemCol));
    }
    return seq;
  }

  // A map (one or more `key: value` lines at `indent`) or a lone scalar.
  private parseMapOrScalar(indent: number): YNode {
    const l = this.lines[this.i];
    const { value: first, end } = readScalar(l.text, 0, l.no, true);
    const afterKey = skipSpaces(l.text, end);
    if (l.text[afterKey] !== ':') {
      if (!atLineEnd(l.text, end)) throw new YamlError(`Unexpected content at line ${l.no}: ${l.text}`);
      this.i++;
      const next = this.lines[this.i];
      if (next && next.indent > indent) throw new YamlError(`Multi-line scalars are not supported in aria templates (line ${next.no})`);
      return first;
    }
    const map: YMap = { kind: 'map', entries: [], line: l.no };
    for (;;) {
      const cur = this.lines[this.i];
      const { value: key, end: keyEnd } = readScalar(cur.text, 0, cur.no, true);
      const colon = skipSpaces(cur.text, keyEnd);
      if (cur.text[colon] !== ':') throw new YamlError(`Implicit map keys need to be followed by map values (line ${cur.no})`);
      const valueStart = skipSpaces(cur.text, colon + 1);
      this.i++;
      let value: YNode;
      if (valueStart < cur.text.length && cur.text[valueStart] !== '#') {
        const read = readScalar(cur.text, valueStart, cur.no, false);
        if (!atLineEnd(cur.text, read.end)) throw new YamlError(`Unexpected content at line ${cur.no}: ${cur.text}`);
        value = read.value;
        const next = this.lines[this.i];
        if (next && next.indent > indent) throw new YamlError(`Multi-line scalars are not supported in aria templates (line ${next.no})`);
      } else {
        const next = this.lines[this.i];
        // A sequence value may sit at the key's own indentation (`- list:` / `  - item`).
        if (next && isSeqLine(next.text) && next.indent >= indent) value = this.parseSeq(next.indent);
        else if (next && next.indent > indent) value = this.parseMapOrScalar(next.indent);
        else value = { kind: 'scalar', value: null, line: cur.no };
      }
      map.entries.push({ key, value });
      const after = this.lines[this.i];
      if (!after || after.indent !== indent || isSeqLine(after.text)) break;
    }
    return map;
  }
}

function isSeqLine(text: string): boolean {
  return text === '-' || text.startsWith('- ') || text.startsWith('-\t');
}

// ---------------------------------------------------------------------------------------------
// Template conversion (Playwright's `parseAriaSnapshot`).

class ParserError extends Error {
  pos: number;
  constructor(message: string, pos: number) {
    super(message);
    this.pos = pos;
  }
}

class KeyParser {
  private input: string;
  private pos = 0;
  private length: number;

  static parse(text: string): AriaTemplateRoleNode {
    try {
      return new KeyParser(text).parseKey();
    } catch (e) {
      if (e instanceof ParserError) throw new Error(e.message + ':\n\n' + text + '\n' + ' '.repeat(e.pos) + '^\n');
      throw e;
    }
  }

  constructor(input: string) {
    this.input = input;
    this.length = input.length;
  }

  private peek() { return this.input[this.pos] || ''; }
  private next() { return this.pos < this.length ? this.input[this.pos++] : null; }
  private eof() { return this.pos >= this.length; }
  private isWhitespace() { return !this.eof() && /\s/.test(this.peek()); }
  private skipWhitespace() { while (this.isWhitespace()) this.pos++; }

  private readIdentifier(type: 'role' | 'attribute'): string {
    if (this.eof()) this.throwError(`Unexpected end of input when expecting ${type}`);
    const start = this.pos;
    while (!this.eof() && /[a-zA-Z]/.test(this.peek())) this.pos++;
    return this.input.slice(start, this.pos);
  }

  private readString(): string {
    let result = '';
    let escaped = false;
    while (!this.eof()) {
      const ch = this.next();
      if (escaped) { result += ch; escaped = false; }
      else if (ch === '\\') escaped = true;
      else if (ch === '"') return result;
      else result += ch;
    }
    this.throwError('Unterminated string');
  }

  private throwError(message: string, offset = 0): never {
    throw new ParserError(message, offset || this.pos);
  }

  private readRegex(): AriaRegex {
    let result = '';
    let escaped = false;
    let insideClass = false;
    while (!this.eof()) {
      const ch = this.next()!;
      if (escaped) { result += ch; escaped = false; }
      else if (ch === '\\') { escaped = true; result += ch; }
      else if (ch === '/' && !insideClass) {
        try {
          new RegExp(result);
        } catch (e) {
          this.throwError(`Invalid regular expression /${result}/: ${(e as Error).message}`);
        }
        return { pattern: result };
      }
      else if (ch === '[') { insideClass = true; result += ch; }
      else if (ch === ']' && insideClass) { result += ch; insideClass = false; }
      else result += ch;
    }
    this.throwError('Unterminated regex');
  }

  private readStringOrRegex(): string | AriaRegex | null {
    const ch = this.peek();
    if (ch === '"') { this.next(); return normalizeWhitespace(this.readString()); }
    if (ch === '/') { this.next(); return this.readRegex(); }
    return null;
  }

  private readAttributes(result: AriaTemplateRoleNode) {
    let errorPos = this.pos;
    for (;;) {
      this.skipWhitespace();
      if (this.peek() !== '[') break;
      this.next();
      this.skipWhitespace();
      errorPos = this.pos;
      const flagName = this.readIdentifier('attribute');
      this.skipWhitespace();
      let flagValue = '';
      if (this.peek() === '=') {
        this.next();
        this.skipWhitespace();
        errorPos = this.pos;
        while (this.peek() !== ']' && !this.isWhitespace() && !this.eof()) flagValue += this.next();
      }
      this.skipWhitespace();
      if (this.peek() !== ']') this.throwError('Expected ]');
      this.next();
      this.applyAttribute(result, flagName, flagValue || 'true', errorPos);
    }
  }

  parseKey(): AriaTemplateRoleNode {
    this.skipWhitespace();
    const role = this.readIdentifier('role');
    this.skipWhitespace();
    const name = this.readStringOrRegex() || '';
    const result: AriaTemplateRoleNode = { kind: 'role', role, name };
    this.readAttributes(result);
    this.skipWhitespace();
    if (!this.eof()) this.throwError('Unexpected input');
    return result;
  }

  private applyAttribute(node: AriaTemplateRoleNode, key: string, value: string, errorPos: number) {
    const check = (ok: boolean, message: string) => { if (!ok) this.throwError(message, errorPos); };
    switch (key) {
      case 'checked':
        check(value === 'true' || value === 'false' || value === 'mixed', 'Value of "checked" attribute must be a boolean or "mixed"');
        node.checked = value === 'true' ? true : value === 'false' ? false : 'mixed';
        return;
      case 'disabled':
        check(value === 'true' || value === 'false', 'Value of "disabled" attribute must be a boolean');
        node.disabled = value === 'true';
        return;
      case 'expanded':
        check(value === 'true' || value === 'false', 'Value of "expanded" attribute must be a boolean');
        node.expanded = value === 'true';
        return;
      case 'active':
        check(value === 'true' || value === 'false', 'Value of "active" attribute must be a boolean');
        node.active = value === 'true';
        return;
      case 'invalid':
        check(value === 'true' || value === 'false' || value === 'grammar' || value === 'spelling', 'Value of "invalid" attribute must be a boolean, "grammar" or "spelling"');
        node.invalid = value === 'true' ? true : value === 'false' ? false : (value as 'grammar' | 'spelling');
        return;
      case 'level':
        check(!isNaN(Number(value)), 'Value of "level" attribute must be a number');
        node.level = Number(value);
        return;
      case 'pressed':
        check(value === 'true' || value === 'false' || value === 'mixed', 'Value of "pressed" attribute must be a boolean or "mixed"');
        node.pressed = value === 'true' ? true : value === 'false' ? false : 'mixed';
        return;
      case 'selected':
        check(value === 'true' || value === 'false', 'Value of "selected" attribute must be a boolean');
        node.selected = value === 'true';
        return;
    }
    check(false, `Unsupported attribute [${key}]`);
  }
}

/**
 * Parses an aria snapshot template (already unshifted). Throws with Playwright's message when
 * the template is not valid.
 */
export function parseAriaTemplate(text: string): AriaTemplateNode {
  let doc: YNode | null;
  try {
    doc = new YamlReader(text).parseDocument();
  } catch (e) {
    if (e instanceof YamlError) throw new Error(e.message);
    throw e;
  }
  if (!doc || doc.kind !== 'seq') throw new Error('Aria snapshot must be a YAML sequence, elements starting with " -"');

  const convertSeq = (container: AriaTemplateRoleNode, seq: YSeq) => {
    for (const item of seq.items) {
      if (item.kind === 'scalar' && typeof item.value === 'string') {
        container.children = container.children || [];
        container.children.push(KeyParser.parse(item.value));
        continue;
      }
      if (item.kind === 'map') {
        convertMap(container, item);
        continue;
      }
      throw new Error('Sequence items should be strings or maps');
    }
  };

  const convertMap = (container: AriaTemplateRoleNode, map: YMap) => {
    for (const { key, value } of map.entries) {
      container.children = container.children || [];
      if (typeof key.value !== 'string') throw new Error('Only string keys are supported');
      if (key.value === 'text') {
        if (value.kind !== 'scalar' || typeof value.value !== 'string') throw new Error('Text value should be a string');
        container.children.push({ kind: 'text', text: textValue(value.value) });
        continue;
      }
      if (key.value === '/children') {
        if (value.kind !== 'scalar' || (value.value !== 'contain' && value.value !== 'equal' && value.value !== 'deep-equal')) {
          throw new Error('Strict value should be "contain", "equal" or "deep-equal"');
        }
        container.containerMode = value.value;
        continue;
      }
      if (key.value.startsWith('/')) {
        if (value.kind !== 'scalar' || typeof value.value !== 'string') throw new Error('Property value should be a string');
        container.props = container.props ?? {};
        container.props[key.value.slice(1)] = textValue(value.value);
        continue;
      }
      const childNode = KeyParser.parse(key.value);
      if (value.kind === 'scalar') {
        const type = typeof value.value;
        if (value.value === null || (type !== 'string' && type !== 'number' && type !== 'boolean')) {
          throw new Error('Node value should be a string or a sequence');
        }
        container.children.push({ ...childNode, children: [{ kind: 'text', text: textValue(String(value.value)) }] });
        continue;
      }
      if (value.kind === 'seq') {
        container.children.push(childNode);
        convertSeq(childNode, value);
        continue;
      }
      throw new Error('Map values should be strings or sequences');
    }
  };

  const fragment: AriaTemplateRoleNode = { kind: 'role', role: 'fragment' };
  convertSeq(fragment, doc);
  // `- button` targets the button, not its parent.
  if (fragment.children?.length === 1 && (!fragment.containerMode || fragment.containerMode === 'contain')) {
    return fragment.children[0];
  }
  return fragment;
}
