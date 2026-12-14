/**
 * Aria snapshot templates for `toMatchAriaSnapshot`: the YAML a Playwright test writes, parsed
 * into the template tree the page matches against.
 *
 * The template model, the key grammar (`role "name" [attr=value]`) and the error messages are
 * ported from Playwright 1.65 `packages/isomorphic/ariaSnapshot.ts` (Copyright Microsoft
 * Corporation, Apache License 2.0). Playwright reads the YAML with the `yaml` package; this SDK
 * has no runtime dependency, so it includes a self-contained YAML 1.2 parser supporting block and
 * flow collections, block scalars (`|`, `>`), multi-line scalars, anchors/aliases/merge keys,
 * tags, document markers, nested sequences and comments.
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

/** Strips the common indentation and leading/trailing blank lines, preserving internal blank lines for block scalars. */
export function unshiftAriaTemplate(snapshot: string): string {
  const lines = snapshot.split(/\r\n|\n|\r/);
  let start = 0;
  while (start < lines.length && !lines[start].trim()) start++;
  let end = lines.length;
  while (end > start && !lines[end - 1].trim()) end--;
  const trimmed = lines.slice(start, end);
  if (!trimmed.length) return '';
  let prefix = Infinity;
  for (const line of trimmed) {
    if (!line.trim()) continue;
    const m = line.match(/^(\s*)/);
    if (m && m[1].length < prefix) prefix = m[1].length;
  }
  if (!Number.isFinite(prefix)) prefix = 0;
  return trimmed.map((line) => (line.trim() ? line.substring(prefix) : '')).join('\n');
}

function normalizeWhitespace(text: string): string {
  return text.replace(/[\u200b\u00ad]/g, '').replace(/[\r\n\s\t]+/g, ' ').trim();
}

function textValue(value: string): AriaTextValue {
  return { raw: value, normalized: normalizeWhitespace(value) };
}

// ---------------------------------------------------------------------------------------------
// Self-contained YAML 1.2 parser.

export type YScalar = { kind: 'scalar'; value: string | number | boolean | null; line: number; quoted?: boolean };
export type YSeq = { kind: 'seq'; items: YNode[]; line: number };
export type YMap = { kind: 'map'; entries: { key: YScalar; value: YNode }[]; line: number };
export type YNode = YScalar | YSeq | YMap;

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

function applyTagToPlain(raw: string, tag?: string): string | number | boolean | null {
  if (
    tag === '!!str' ||
    tag === '!' ||
    tag === 'tag:yaml.org,2002:str' ||
    tag === '!<tag:yaml.org,2002:str>'
  ) {
    return raw;
  }
  if (tag === '!!null' || tag === 'tag:yaml.org,2002:null' || tag === '!<tag:yaml.org,2002:null>') {
    return null;
  }
  if (tag === '!!bool' || tag === 'tag:yaml.org,2002:bool' || tag === '!<tag:yaml.org,2002:bool>') {
    if (/^(true|True|TRUE)$/.test(raw)) return true;
    if (/^(false|False|FALSE)$/.test(raw)) return false;
  }
  return resolvePlain(raw);
}

const DQ_ESCAPES: Record<string, string> = {
  '0': '\0', a: '\x07', b: '\b', t: '\t', '\t': '\t', n: '\n', v: '\v', f: '\f', r: '\r', e: '\x1b',
  ' ': ' ', '"': '"', '/': '/', '\\': '\\', N: '\u0085', _: '\u00a0', L: '\u2028', P: '\u2029',
};

function skipSpaces(text: string, pos: number): number {
  while (pos < text.length && (text[pos] === ' ' || text[pos] === '\t')) pos++;
  return pos;
}

function atLineEnd(text: string, pos: number): boolean {
  const p = skipSpaces(text, pos);
  return p >= text.length || text[p] === '#';
}

function isSeqLine(text: string): boolean {
  return text === '-' || text.startsWith('- ') || text.startsWith('-\t');
}

function isDocStart(raw: string): boolean {
  return raw === '---' || /^---[\s\t]/.test(raw);
}

function isDocEnd(raw: string): boolean {
  return raw === '...' || /^\.\.\.[\s\t]/.test(raw);
}

function leadingSpaces(raw: string): number {
  let n = 0;
  while (n < raw.length && raw[n] === ' ') n++;
  return n;
}

type NodeProps = { anchor?: string; tag?: string; pos: number };

function readProps(text: string, pos: number, lineNo: number): NodeProps {
  let anchor: string | undefined;
  let tag: string | undefined;
  let p = skipSpaces(text, pos);
  while (p < text.length) {
    const ch = text[p];
    if (ch === '&') {
      if (anchor !== undefined) throw new YamlError(`Duplicate anchor at line ${lineNo}`);
      const start = p + 1;
      let end = start;
      while (end < text.length && !/[\s\[\]{},]/.test(text[end])) end++;
      if (end === start) throw new YamlError(`Empty anchor name at line ${lineNo}`);
      anchor = text.slice(start, end);
      p = skipSpaces(text, end);
      continue;
    }
    if (ch === '!') {
      if (tag !== undefined) throw new YamlError(`Duplicate tag at line ${lineNo}`);
      let end = p + 1;
      if (text[end] === '<') {
        end++;
        while (end < text.length && text[end] !== '>') end++;
        if (end >= text.length) throw new YamlError(`Unterminated verbatim tag at line ${lineNo}`);
        end++;
      } else {
        while (end < text.length && !/[\s\[\]{},]/.test(text[end])) end++;
      }
      tag = text.slice(p, end);
      p = skipSpaces(text, end);
      continue;
    }
    break;
  }
  return { anchor, tag, pos: p };
}

function readAliasName(text: string, pos: number, lineNo: number): { name: string; end: number } {
  const start = pos + 1;
  let end = start;
  while (end < text.length && !/[\s\[\]{},]/.test(text[end])) end++;
  if (end === start) throw new YamlError(`Empty alias name at line ${lineNo}`);
  return { name: text.slice(start, end), end };
}

/** Merge `<<` entries into a map's entry list without overwriting keys already present in the map. */
function finalizeMapEntries(
  rawEntries: { key: YScalar; value: YNode }[],
  lineNo: number
): { key: YScalar; value: YNode }[] {
  const hasMerge = rawEntries.some((e) => !e.key.quoted && e.key.value === '<<');
  if (!hasMerge) return rawEntries;

  const explicitKeys = new Set<string>();
  for (const e of rawEntries) {
    if (!e.key.quoted && e.key.value === '<<') continue;
    explicitKeys.add(String(e.key.value));
  }

  const out: { key: YScalar; value: YNode }[] = [];
  const mergedKeys = new Set<string>();
  const addFromMap = (m: YMap) => {
    for (const entry of m.entries) {
      const k = String(entry.key.value);
      if (!explicitKeys.has(k) && !mergedKeys.has(k)) {
        mergedKeys.add(k);
        out.push(entry);
      }
    }
  };

  for (const e of rawEntries) {
    if (!e.key.quoted && e.key.value === '<<') {
      if (e.value.kind === 'map') {
        addFromMap(e.value);
      } else if (e.value.kind === 'seq') {
        for (const item of e.value.items) {
          if (item.kind !== 'map') {
            throw new YamlError(`Merge key "<<" sequence must contain only mappings (line ${lineNo})`);
          }
          addFromMap(item);
        }
      } else {
        throw new YamlError(`Merge key "<<" value must be a mapping or sequence of mappings (line ${lineNo})`);
      }
      continue;
    }
    out.push(e);
  }
  return out;
}

/** Checks whether a trimmed block line starts a mapping entry (`key:` or `key: val`). */
function lineHasMappingColon(trimmed: string): boolean {
  if (!trimmed || trimmed.startsWith('#') || isSeqLine(trimmed)) return false;
  let i = 0;
  const ch = trimmed[0];
  if (ch === '"') {
    i++;
    while (i < trimmed.length) {
      if (trimmed[i] === '\\') { i += 2; continue; }
      if (trimmed[i] === '"') { i++; break; }
      i++;
    }
    i = skipSpaces(trimmed, i);
    return trimmed[i] === ':' && (i + 1 === trimmed.length || /\s/.test(trimmed[i + 1]));
  }
  if (ch === "'") {
    i++;
    while (i < trimmed.length) {
      if (trimmed[i] === "'") {
        if (trimmed[i + 1] === "'") { i += 2; continue; }
        i++;
        break;
      }
      i++;
    }
    i = skipSpaces(trimmed, i);
    return trimmed[i] === ':' && (i + 1 === trimmed.length || /\s/.test(trimmed[i + 1]));
  }
  while (i < trimmed.length) {
    if (trimmed[i] === '#' && i > 0 && /\s/.test(trimmed[i - 1])) return false;
    if (trimmed[i] === ':' && (i + 1 === trimmed.length || /\s/.test(trimmed[i + 1]))) return true;
    i++;
  }
  return false;
}

type LineView = { indent: number; text: string; no: number; rawCol: number };

class YamlReader {
  private rawLines: string[];
  private lineIdx = 0;
  private overlay: { lineIdx: number; indent: number; text: string; rawCol: number } | null = null;
  private anchors = new Map<string, YNode>();

  constructor(source: string) {
    this.rawLines = source.split(/\r\n|\n|\r/);
  }

  private advanceLine(toIdx?: number) {
    this.lineIdx = toIdx ?? this.lineIdx + 1;
    this.overlay = null;
  }

  private skipBlankAndComments() {
    if (this.overlay && this.overlay.lineIdx === this.lineIdx) return;
    while (this.lineIdx < this.rawLines.length) {
      const raw = this.rawLines[this.lineIdx];
      const trimmed = raw.trim();
      if (!trimmed || trimmed.startsWith('#')) {
        this.lineIdx++;
        continue;
      }
      break;
    }
  }

  private peekLine(): LineView | null {
    if (this.overlay && this.overlay.lineIdx === this.lineIdx) {
      return {
        indent: this.overlay.indent,
        text: this.overlay.text,
        no: this.lineIdx + 1,
        rawCol: this.overlay.rawCol,
      };
    }
    this.skipBlankAndComments();
    if (this.lineIdx >= this.rawLines.length) return null;
    const raw = this.rawLines[this.lineIdx];
    const leadMatch = raw.match(/^\s*/)!;
    if (/\t/.test(leadMatch[0])) {
      throw new YamlError(`Tabs are not allowed as indentation (line ${this.lineIdx + 1})`);
    }
    const text = raw.trimEnd();
    const trimmed = text.trimStart();
    const indent = text.length - trimmed.length;
    return { indent, text: trimmed, no: this.lineIdx + 1, rawCol: indent };
  }

  private resolveAlias(name: string, lineNo: number): YNode {
    const target = this.anchors.get(name);
    if (!target) throw new YamlError(`Undefined alias *${name} at line ${lineNo}`);
    return target;
  }

  private registerAnchor(anchor: string | undefined, node: YNode): YNode {
    if (anchor !== undefined) this.anchors.set(anchor, node);
    return node;
  }

  parseDocument(): YNode | null {
    this.skipBlankAndComments();
    if (this.lineIdx >= this.rawLines.length) return null;

    // Optional document start marker `---`
    const firstRaw = this.rawLines[this.lineIdx];
    if (isDocStart(firstRaw)) {
      const rest = firstRaw.slice(3).trim();
      if (!rest || rest.startsWith('#')) {
        this.advanceLine();
        this.skipBlankAndComments();
        if (this.lineIdx >= this.rawLines.length) return null;
      } else {
        const startCol = firstRaw.indexOf(rest, 3);
        this.overlay = { lineIdx: this.lineIdx, indent: 0, text: rest, rawCol: startCol };
      }
    }

    const first = this.peekLine();
    if (!first || (first.indent === 0 && isDocEnd(first.text))) return null;

    const node = this.parseBlockNodeAt(first, -1);

    // Optional document end marker `...`
    const trailing = this.peekLine();
    if (trailing && trailing.indent === 0 && isDocEnd(trailing.text)) {
      return node;
    }
    if (trailing) {
      throw new YamlError(`Unexpected content at line ${trailing.no}: ${trailing.text}`);
    }
    return node;
  }

  private parseSeq(indent: number): YSeq {
    const startLine = this.peekLine()!;
    const seq: YSeq = { kind: 'seq', items: [], line: startLine.no };
    for (;;) {
      const l = this.peekLine();
      if (!l) break;
      if (l.indent === 0 && (isDocStart(l.text) || isDocEnd(l.text))) break;
      if (l.indent < indent) break;
      if (l.indent > indent) throw new YamlError(`Bad indentation of a sequence entry (line ${l.no})`);
      if (!isSeqLine(l.text)) break;

      const rest = l.text.slice(1);
      const contentOffset = rest.length - rest.trimStart().length + 1;
      const content = l.text.slice(contentOffset);
      const itemCol = indent + contentOffset;
      const itemRawCol = l.rawCol + contentOffset;

      if (!content || content.startsWith('#')) {
        // `-` alone: the item is on the next, deeper lines (or is empty).
        this.advanceLine();
        const next = this.peekLine();
        if (next && next.indent > indent && !(next.indent === 0 && (isDocStart(next.text) || isDocEnd(next.text)))) {
          seq.items.push(this.parseBlockNodeAt(next, indent));
        } else {
          seq.items.push({ kind: 'scalar', value: null, line: l.no });
        }
        continue;
      }

      if (isSeqLine(content)) {
        // Compact nested sequence on the same line: `- - item`
        this.overlay = { lineIdx: this.lineIdx, indent: itemCol, text: content, rawCol: itemRawCol };
        seq.items.push(this.parseSeq(itemCol));
        continue;
      }

      // Check for leading anchor/tag on the sequence item
      if (content[0] === '&' || content[0] === '!') {
        const props = readProps(content, 0, l.no);
        if (atLineEnd(content, props.pos)) {
          // `- &anchor` alone on the line: anchors the indented node on the next line
          this.advanceLine();
          const next = this.peekLine();
          let itemNode: YNode;
          if (next && next.indent > indent && !(next.indent === 0 && (isDocStart(next.text) || isDocEnd(next.text)))) {
            itemNode = this.parseBlockNodeAt(next, indent, props.tag);
          } else {
            itemNode = { kind: 'scalar', value: applyTagToPlain('', props.tag), line: l.no };
          }
          seq.items.push(this.registerAnchor(props.anchor, itemNode));
          continue;
        }
        const afterProps = content.slice(props.pos);
        const afterRawCol = itemRawCol + props.pos;
        if (afterProps[0] === '[' || afterProps[0] === '{') {
          const flowNode = this.parseFlowFrom(this.lineIdx, afterRawCol);
          seq.items.push(this.registerAnchor(props.anchor, flowNode));
          continue;
        }
        if (afterProps[0] === '|' || afterProps[0] === '>') {
          const blockNode = this.parseBlockScalar(afterProps, 0, indent, l.no);
          seq.items.push(this.registerAnchor(props.anchor, blockNode));
          continue;
        }
        if (afterProps[0] === '*') {
          const { name, end } = readAliasName(afterProps, 0, l.no);
          if (!atLineEnd(afterProps, end)) throw new YamlError(`Unexpected content after alias at line ${l.no}`);
          this.advanceLine();
          seq.items.push(this.registerAnchor(props.anchor, this.resolveAlias(name, l.no)));
          continue;
        }
        if (isSeqLine(afterProps)) {
          this.overlay = { lineIdx: this.lineIdx, indent: itemCol + props.pos, text: afterProps, rawCol: afterRawCol };
          seq.items.push(this.registerAnchor(props.anchor, this.parseSeq(itemCol + props.pos)));
          continue;
        }
        // Scalar or map following props on the same line
        this.overlay = { lineIdx: this.lineIdx, indent: itemCol, text: afterProps, rawCol: afterRawCol };
        const node = this.parseMapOrScalar(itemCol, indent, props.tag);
        seq.items.push(this.registerAnchor(props.anchor, node));
        continue;
      }

      if (content[0] === '*') {
        const { name, end } = readAliasName(content, 0, l.no);
        if (!atLineEnd(content, end)) {
          // Could be an alias used as a map key? Not standard in aria, reject cleanly if not colon.
          throw new YamlError(`Unexpected content after alias at line ${l.no}`);
        }
        this.advanceLine();
        seq.items.push(this.resolveAlias(name, l.no));
        continue;
      }

      if (content[0] === '[' || content[0] === '{') {
        seq.items.push(this.parseFlowFrom(this.lineIdx, itemRawCol));
        continue;
      }

      if (content[0] === '|' || content[0] === '>') {
        seq.items.push(this.parseBlockScalar(content, 0, indent, l.no));
        continue;
      }

      // Re-read the item as if its content started a line of its own at `itemCol`.
      this.overlay = { lineIdx: this.lineIdx, indent: itemCol, text: content, rawCol: itemRawCol };
      seq.items.push(this.parseMapOrScalar(itemCol, indent));
    }
    return seq;
  }

  private parseBlockNodeAt(next: LineView, parentIndent: number, tag?: string): YNode {
    if (isSeqLine(next.text)) return this.parseSeq(next.indent);
    if (next.text[0] === '[' || next.text[0] === '{') return this.parseFlowFrom(this.lineIdx, next.rawCol);
    if (next.text[0] === '|' || next.text[0] === '>') return this.parseBlockScalar(next.text, 0, parentIndent, next.no);
    if (next.text[0] === '&' || next.text[0] === '!') {
      const props = readProps(next.text, 0, next.no);
      const effTag = props.tag ?? tag;
      if (atLineEnd(next.text, props.pos)) {
        this.advanceLine();
        const deeper = this.peekLine();
        const inner = deeper && deeper.indent > parentIndent
          ? this.parseBlockNodeAt(deeper, parentIndent, effTag)
          : ({ kind: 'scalar', value: applyTagToPlain('', effTag), line: next.no } as YScalar);
        return this.registerAnchor(props.anchor, inner);
      }
      const after = next.text.slice(props.pos);
      const afterRawCol = next.rawCol + props.pos;
      if (after[0] === '[' || after[0] === '{') {
        return this.registerAnchor(props.anchor, this.parseFlowFrom(this.lineIdx, afterRawCol));
      }
      if (after[0] === '|' || after[0] === '>') {
        return this.registerAnchor(props.anchor, this.parseBlockScalar(after, 0, parentIndent, next.no));
      }
      if (after[0] === '*') {
        const { name, end } = readAliasName(after, 0, next.no);
        if (!atLineEnd(after, end)) throw new YamlError(`Unexpected content after alias at line ${next.no}`);
        this.advanceLine();
        return this.registerAnchor(props.anchor, this.resolveAlias(name, next.no));
      }
      this.overlay = { lineIdx: this.lineIdx, indent: next.indent, text: after, rawCol: afterRawCol };
      return this.registerAnchor(props.anchor, this.parseMapOrScalar(next.indent, parentIndent, effTag));
    }
    if (next.text[0] === '*') {
      const { name, end } = readAliasName(next.text, 0, next.no);
      if (!atLineEnd(next.text, end)) throw new YamlError(`Unexpected content after alias at line ${next.no}`);
      this.advanceLine();
      return this.resolveAlias(name, next.no);
    }
    return this.parseMapOrScalar(next.indent, parentIndent, tag);
  }

  /** Reads a double-quoted or single-quoted scalar, spanning multiple lines if needed. */
  private readQuotedScalar(
    startLineIdx: number,
    startCol: number,
    quote: '"' | "'"
  ): { value: YScalar; endLineIdx: number; endCol: number } {
    const startLineNo = startLineIdx + 1;
    let out = '';
    let li = startLineIdx;
    let col = startCol + 1;
    const isDouble = quote === '"';

    for (;;) {
      if (li >= this.rawLines.length) {
        throw new YamlError(`Missing closing ${quote}quote at line ${startLineNo}`);
      }
      const line = this.rawLines[li];
      if (col >= line.length) {
        // Multi-line quoted scalar: fold line break(s).
        out = out.replace(/[ \t]+$/, '');
        let emptyCount = 0;
        li++;
        while (li < this.rawLines.length && this.rawLines[li].trim() === '') {
          emptyCount++;
          li++;
        }
        if (li >= this.rawLines.length) {
          throw new YamlError(`Missing closing ${quote}quote at line ${startLineNo}`);
        }
        out += emptyCount === 0 ? ' ' : '\n'.repeat(emptyCount);
        col = skipSpaces(this.rawLines[li], 0);
        continue;
      }

      const ch = line[col];
      if (isDouble) {
        if (ch === '"') {
          return {
            value: { kind: 'scalar', value: out, line: startLineNo, quoted: true },
            endLineIdx: li,
            endCol: col + 1,
          };
        }
        if (ch === '\\') {
          const n = line[col + 1];
          if (n === undefined) {
            // Escaped newline: line continuation without inserting space, trim leading ws on next line.
            li++;
            if (li >= this.rawLines.length) {
              throw new YamlError(`Missing closing "quote at line ${startLineNo}`);
            }
            col = skipSpaces(this.rawLines[li], 0);
            continue;
          }
          if (n === 'x' || n === 'u' || n === 'U') {
            const len = n === 'x' ? 2 : n === 'u' ? 4 : 8;
            const hex = line.slice(col + 2, col + 2 + len);
            if (!/^[0-9a-fA-F]+$/.test(hex) || hex.length !== len) {
              throw new YamlError(`Invalid escape sequence at line ${li + 1}`);
            }
            out += String.fromCodePoint(parseInt(hex, 16));
            col += 2 + len;
            continue;
          }
          if (!(n in DQ_ESCAPES)) {
            throw new YamlError(`Invalid escape sequence \\${n} at line ${li + 1}`);
          }
          out += DQ_ESCAPES[n];
          col += 2;
          continue;
        }
        out += ch;
        col++;
      } else {
        if (ch === "'") {
          if (line[col + 1] === "'") {
            out += "'";
            col += 2;
            continue;
          }
          return {
            value: { kind: 'scalar', value: out, line: startLineNo, quoted: true },
            endLineIdx: li,
            endCol: col + 1,
          };
        }
        out += ch;
        col++;
      }
    }
  }

  /** Reads a plain scalar on a single line segment (starting at `pos` of `text`). */
  private readPlainSegment(
    text: string,
    pos: number,
    lineNo: number,
    asKey: boolean
  ): { raw: string; end: number } {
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
    return { raw, end: pos + raw.length };
  }

  /** Collects continuation lines for a multi-line plain scalar in block context. */
  private readPlainContinuations(firstRaw: string, minIndent: number, tag?: string): string | number | boolean | null {
    let acc = firstRaw;
    for (;;) {
      // Count any blank lines ahead without advancing past non-continuation lines.
      let scan = this.lineIdx;
      let emptyCount = 0;
      while (scan < this.rawLines.length && this.rawLines[scan].trim() === '') {
        emptyCount++;
        scan++;
      }
      if (scan >= this.rawLines.length) break;
      const raw = this.rawLines[scan];
      const lead = raw.match(/^\s*/)![0];
      if (/\t/.test(lead)) break;
      const trimmed = raw.trimEnd().trimStart();
      if (!trimmed || trimmed.startsWith('#')) break;
      const ind = raw.trimEnd().length - trimmed.length;
      if (ind < minIndent) break;
      if (ind === 0 && (isDocStart(trimmed) || isDocEnd(trimmed))) break;
      if (isSeqLine(trimmed) || lineHasMappingColon(trimmed)) break;

      // Strip trailing comment if present
      let end = trimmed.length;
      for (let i = 1; i < trimmed.length; i++) {
        if (trimmed[i] === '#' && /\s/.test(trimmed[i - 1])) {
          end = i;
          break;
        }
      }
      const part = trimmed.slice(0, end).trimEnd();
      acc += (emptyCount === 0 ? ' ' : '\n'.repeat(emptyCount)) + part;
      this.advanceLine(scan + 1);
    }
    return applyTagToPlain(acc, tag);
  }

  /** Parses a block scalar (`|` or `>`) whose header starts at `pos` of `headerLine`. */
  private parseBlockScalar(headerLine: string, pos: number, parentIndent: number, lineNo: number): YScalar {
    const style = headerLine[pos] as '|' | '>';
    let p = pos + 1;
    let chomp: 'clip' | 'strip' | 'keep' = 'clip';
    let explicitIndent = 0;

    while (p < headerLine.length && headerLine[p] !== ' ' && headerLine[p] !== '\t' && headerLine[p] !== '#') {
      const ch = headerLine[p];
      if (ch === '-' && chomp === 'clip') {
        chomp = 'strip';
        p++;
      } else if (ch === '+' && chomp === 'clip') {
        chomp = 'keep';
        p++;
      } else if (ch >= '1' && ch <= '9' && explicitIndent === 0) {
        explicitIndent = Number(ch);
        p++;
      } else {
        throw new YamlError(`Invalid block scalar header at line ${lineNo}`);
      }
    }
    if (!atLineEnd(headerLine, p)) {
      throw new YamlError(`Invalid block scalar header at line ${lineNo}`);
    }

    this.advanceLine();

    // Determine content indentation
    let contentIndent: number;
    if (explicitIndent > 0) {
      contentIndent = (parentIndent < 0 ? 0 : parentIndent) + explicitIndent;
    } else {
      let scan = this.lineIdx;
      let maxEmptySpaces = 0;
      contentIndent = -1;
      while (scan < this.rawLines.length) {
        const raw = this.rawLines[scan];
        if (raw.trim() === '') {
          const sp = leadingSpaces(raw);
          if (sp > maxEmptySpaces) maxEmptySpaces = sp;
          scan++;
          continue;
        }
        const ind = leadingSpaces(raw);
        if (ind === 0 && (isDocStart(raw) || isDocEnd(raw))) break;
        if (ind > parentIndent) {
          contentIndent = ind;
        }
        break;
      }
      if (contentIndent === -1) {
        contentIndent = Math.max(parentIndent + 1, maxEmptySpaces);
      }
    }

    const collected: { empty: boolean; text: string }[] = [];
    while (this.lineIdx < this.rawLines.length) {
      const raw = this.rawLines[this.lineIdx];
      if (raw.trim() === '') {
        collected.push({ empty: true, text: raw.length > contentIndent ? raw.slice(contentIndent) : '' });
        this.lineIdx++;
        continue;
      }
      const ind = leadingSpaces(raw);
      if (ind < contentIndent) break;
      if (ind === 0 && (isDocStart(raw) || isDocEnd(raw))) break;
      collected.push({ empty: false, text: raw.slice(contentIndent) });
      this.lineIdx++;
    }
    this.overlay = null;

    // Split trailing empty lines. When the input ended with a trailing newline, `split` produces
    // one final empty string at EOF which terminates the preceding line rather than adding an
    // extra blank line.
    const endedAtEofTrailingEmpty =
      this.lineIdx === this.rawLines.length &&
      this.rawLines.length > 0 &&
      this.rawLines[this.rawLines.length - 1] === '';
    let trailingEmpty = 0;
    while (collected.length > 0 && collected[collected.length - 1].empty) {
      collected.pop();
      trailingEmpty++;
    }
    if (endedAtEofTrailingEmpty && trailingEmpty > 0) {
      trailingEmpty--;
    }

    if (collected.length === 0) {
      const val = chomp === 'keep' ? '\n'.repeat(trailingEmpty) : '';
      return { kind: 'scalar', value: val, line: lineNo, quoted: true };
    }

    let body = '';
    if (style === '|') {
      body = collected.map((c) => (c.empty ? c.text : c.text)).join('\n');
    } else {
      // Folded block scalar (`>`)
      let idx = 0;
      let prevMoreIndented = false;
      let hadContent = false;
      while (idx < collected.length) {
        if (collected[idx].empty) {
          let emptyRun = 0;
          while (idx < collected.length && collected[idx].empty) {
            emptyRun++;
            idx++;
          }
          if (!hadContent) {
            body += '\n'.repeat(emptyRun);
          } else if (idx < collected.length) {
            const nextMore = collected[idx].text.startsWith(' ') || collected[idx].text.startsWith('\t');
            body += '\n'.repeat(prevMoreIndented || nextMore ? emptyRun + 1 : emptyRun);
          }
          continue;
        }
        const curText = collected[idx].text;
        const curMore = curText.startsWith(' ') || curText.startsWith('\t');
        if (hadContent && !collected[idx - 1].empty) {
          body += prevMoreIndented || curMore ? '\n' : ' ';
        }
        body += curText;
        hadContent = true;
        prevMoreIndented = curMore;
        idx++;
      }
    }

    if (chomp === 'clip') body += '\n';
    else if (chomp === 'keep') body += '\n'.repeat(1 + trailingEmpty);

    return { kind: 'scalar', value: body, line: lineNo, quoted: true };
  }

  /** Parses a flow collection (`[...]` or `{...}`) starting at `(startLineIdx, startCol)`. */
  private parseFlowFrom(startLineIdx: number, startCol: number): YNode {
    const cursor = { line: startLineIdx, col: startCol };

    const peek = (): string => {
      if (cursor.line >= this.rawLines.length) return '';
      const ln = this.rawLines[cursor.line];
      return cursor.col < ln.length ? ln[cursor.col] : '\n';
    };

    const advance = () => {
      if (cursor.line >= this.rawLines.length) return;
      const ln = this.rawLines[cursor.line];
      if (cursor.col < ln.length) {
        cursor.col++;
      } else {
        cursor.line++;
        cursor.col = 0;
      }
    };

    const skipWsAndComments = () => {
      while (cursor.line < this.rawLines.length) {
        const ln = this.rawLines[cursor.line];
        if (cursor.col >= ln.length) {
          cursor.line++;
          cursor.col = 0;
          continue;
        }
        const ch = ln[cursor.col];
        if (ch === ' ' || ch === '\t') {
          cursor.col++;
          continue;
        }
        if (ch === '#') {
          cursor.line++;
          cursor.col = 0;
          continue;
        }
        break;
      }
    };

    const isFlowIndicator = (ch: string) =>
      ch === ',' || ch === '[' || ch === ']' || ch === '{' || ch === '}';

    const readFlowQuoted = (quote: '"' | "'"): YScalar => {
      const res = this.readQuotedScalar(cursor.line, cursor.col, quote);
      cursor.line = res.endLineIdx;
      cursor.col = res.endCol;
      return res.value;
    };

    const readFlowPlain = (tag?: string): YScalar => {
      const startLineNo = cursor.line + 1;
      let acc = '';
      let firstSegment = true;
      for (;;) {
        const ln = this.rawLines[cursor.line];
        let segStart = cursor.col;
        let i = segStart;
        let hitStop = false;
        while (i < ln.length) {
          const ch = ln[i];
          if (isFlowIndicator(ch)) { hitStop = true; break; }
          if (ch === '#' && i > segStart && /\s/.test(ln[i - 1])) { hitStop = true; break; }
          if (ch === ':') {
            const next = ln[i + 1];
            if (next === undefined || /\s/.test(next) || isFlowIndicator(next)) {
              hitStop = true;
              break;
            }
          }
          i++;
        }
        const seg = ln.slice(segStart, i).trimEnd();
        if (firstSegment) {
          acc = seg;
          firstSegment = false;
        } else {
          acc += seg;
        }
        cursor.col = i;
        if (hitStop || cursor.col < ln.length) break;

        // Check if plain scalar continues on next line inside flow context
        let scanLine = cursor.line + 1;
        let emptyCount = 0;
        while (scanLine < this.rawLines.length && this.rawLines[scanLine].trim() === '') {
          emptyCount++;
          scanLine++;
        }
        if (scanLine >= this.rawLines.length) break;
        const nextLn = this.rawLines[scanLine];
        const nextCol = skipSpaces(nextLn, 0);
        const nextCh = nextLn[nextCol];
        if (!nextCh || nextCh === '#' || isFlowIndicator(nextCh)) break;
        if (nextCh === ':' && (nextCol + 1 >= nextLn.length || /\s/.test(nextLn[nextCol + 1]) || isFlowIndicator(nextLn[nextCol + 1]))) break;
        acc += emptyCount === 0 ? ' ' : '\n'.repeat(emptyCount);
        cursor.line = scanLine;
        cursor.col = nextCol;
      }
      return { kind: 'scalar', value: applyTagToPlain(acc, tag), line: startLineNo };
    };

    const readFlowNode = (): YNode => {
      skipWsAndComments();
      const lineNo = cursor.line + 1;
      let anchor: string | undefined;
      let tag: string | undefined;

      while (cursor.line < this.rawLines.length) {
        const ch = peek();
        if (ch === '&') {
          const ln = this.rawLines[cursor.line];
          const p = readProps(ln, cursor.col, lineNo);
          if (p.anchor !== undefined) anchor = p.anchor;
          if (p.tag !== undefined) tag = p.tag;
          cursor.col = p.pos;
          skipWsAndComments();
          continue;
        }
        if (ch === '!') {
          const ln = this.rawLines[cursor.line];
          const p = readProps(ln, cursor.col, lineNo);
          if (p.anchor !== undefined) anchor = p.anchor;
          if (p.tag !== undefined) tag = p.tag;
          cursor.col = p.pos;
          skipWsAndComments();
          continue;
        }
        break;
      }

      const ch = peek();
      if (ch === '*') {
        const ln = this.rawLines[cursor.line];
        const { name, end } = readAliasName(ln, cursor.col, cursor.line + 1);
        cursor.col = end;
        return this.registerAnchor(anchor, this.resolveAlias(name, cursor.line + 1));
      }
      if (ch === '[') {
        return this.registerAnchor(anchor, readFlowSeq());
      }
      if (ch === '{') {
        return this.registerAnchor(anchor, readFlowMap());
      }
      if (ch === '"' || ch === "'") {
        return this.registerAnchor(anchor, readFlowQuoted(ch));
      }
      return this.registerAnchor(anchor, readFlowPlain(tag));
    };

    const readFlowSeq = (): YSeq => {
      const seqLine = cursor.line + 1;
      advance(); // consume '['
      const items: YNode[] = [];
      for (;;) {
        skipWsAndComments();
        if (cursor.line >= this.rawLines.length) {
          throw new YamlError(`Unterminated flow sequence starting at line ${seqLine}`);
        }
        if (peek() === ']') {
          advance();
          break;
        }
        const itemLine = cursor.line + 1;
        const node = readFlowNode();
        skipWsAndComments();
        // Single-pair flow mapping inside a flow sequence: `[key: value]`
        if (peek() === ':') {
          const ln = this.rawLines[cursor.line];
          const nextCh = ln[cursor.col + 1];
          if (nextCh === undefined || /\s/.test(nextCh) || isFlowIndicator(nextCh)) {
            if (node.kind !== 'scalar') {
              throw new YamlError(`Complex flow mapping keys are not supported (line ${itemLine})`);
            }
            advance(); // consume ':'
            skipWsAndComments();
            let val: YNode;
            if (peek() === ',' || peek() === ']') {
              val = { kind: 'scalar', value: null, line: cursor.line + 1 };
            } else {
              val = readFlowNode();
            }
            items.push({ kind: 'map', entries: [{ key: node, value: val }], line: itemLine });
          } else {
            items.push(node);
          }
        } else {
          items.push(node);
        }
        skipWsAndComments();
        const sep = peek();
        if (sep === ',') {
          advance();
          continue;
        }
        if (sep === ']') {
          advance();
          break;
        }
        throw new YamlError(`Expected "," or "]" in flow sequence at line ${cursor.line + 1}`);
      }
      return { kind: 'seq', items, line: seqLine };
    };

    const readFlowMap = (): YMap => {
      const mapLine = cursor.line + 1;
      advance(); // consume '{'
      const rawEntries: { key: YScalar; value: YNode }[] = [];
      for (;;) {
        skipWsAndComments();
        if (cursor.line >= this.rawLines.length) {
          throw new YamlError(`Unterminated flow mapping starting at line ${mapLine}`);
        }
        if (peek() === '}') {
          advance();
          break;
        }
        const entryLine = cursor.line + 1;
        const keyNode = readFlowNode();
        if (keyNode.kind !== 'scalar') {
          throw new YamlError(`Complex flow mapping keys are not supported (line ${entryLine})`);
        }
        skipWsAndComments();
        let value: YNode;
        if (peek() === ':') {
          advance(); // consume ':'
          skipWsAndComments();
          if (peek() === ',' || peek() === '}') {
            value = { kind: 'scalar', value: null, line: cursor.line + 1 };
          } else {
            value = readFlowNode();
          }
        } else if (peek() === ',' || peek() === '}') {
          value = { kind: 'scalar', value: null, line: entryLine };
        } else {
          throw new YamlError(`Expected ":" in flow mapping at line ${cursor.line + 1}`);
        }
        rawEntries.push({ key: keyNode, value });
        skipWsAndComments();
        const sep = peek();
        if (sep === ',') {
          advance();
          continue;
        }
        if (sep === '}') {
          advance();
          break;
        }
        throw new YamlError(`Expected "," or "}" in flow mapping at line ${cursor.line + 1}`);
      }
      return { kind: 'map', entries: finalizeMapEntries(rawEntries, mapLine), line: mapLine };
    };

    const result = readFlowNode();
    if (cursor.line < this.rawLines.length) {
      if (!atLineEnd(this.rawLines[cursor.line], cursor.col)) {
        throw new YamlError(`Unexpected content after flow collection at line ${cursor.line + 1}`);
      }
      this.advanceLine(cursor.line + 1);
    } else {
      this.advanceLine(cursor.line);
    }
    return result;
  }

  /** Reads a key or lone scalar at the start of the current line (supporting multi-line quoted scalars). */
  private readLineLeadingScalar(
    l: LineView,
    asKey: boolean,
    tag?: string
  ): { value: YScalar; endLineIdx: number; endCol: number; isQuoted: boolean } {
    const ch = l.text[0];
    if (ch === '"' || ch === "'") {
      const res = this.readQuotedScalar(this.lineIdx, l.rawCol, ch);
      return { value: res.value, endLineIdx: res.endLineIdx, endCol: res.endCol, isQuoted: true };
    }
    const seg = this.readPlainSegment(l.text, 0, l.no, asKey);
    return {
      value: { kind: 'scalar', value: applyTagToPlain(seg.raw, tag), line: l.no },
      endLineIdx: this.lineIdx,
      endCol: l.rawCol + seg.end,
      isQuoted: false,
    };
  }

  // A map (one or more `key: value` lines at `indent`) or a lone scalar.
  private parseMapOrScalar(indent: number, parentIndent: number, tag?: string): YNode {
    const l = this.peekLine()!;
    const firstRead = this.readLineLeadingScalar(l, true, tag);
    const endRawLine = this.rawLines[firstRead.endLineIdx];
    const afterKey = skipSpaces(endRawLine, firstRead.endCol);
    const hasColon =
      endRawLine[afterKey] === ':' &&
      (afterKey + 1 === endRawLine.length || /\s/.test(endRawLine[afterKey + 1]));

    if (!hasColon) {
      if (!atLineEnd(endRawLine, firstRead.endCol)) {
        throw new YamlError(`Unexpected content at line ${firstRead.endLineIdx + 1}: ${l.text}`);
      }
      this.advanceLine(firstRead.endLineIdx + 1);
      if (!firstRead.isQuoted) {
        // Check for multi-line plain scalar continuation
        const rawFirst = this.readPlainSegment(l.text, 0, l.no, true).raw;
        const minContIndent = parentIndent < 0 ? indent + 1 : Math.min(indent, parentIndent + 1);
        const combined = this.readPlainContinuations(rawFirst, minContIndent, tag);
        return { kind: 'scalar', value: combined, line: l.no };
      }
      return firstRead.value;
    }

    const mapLine = l.no;
    const rawEntries: { key: YScalar; value: YNode }[] = [];
    for (;;) {
      const cur = this.peekLine()!;
      const keyRead = this.readLineLeadingScalar(cur, true);
      const keyEndRaw = this.rawLines[keyRead.endLineIdx];
      const colon = skipSpaces(keyEndRaw, keyRead.endCol);
      if (keyEndRaw[colon] !== ':') {
        throw new YamlError(`Implicit map keys need to be followed by map values (line ${cur.no})`);
      }
      const valueStart = skipSpaces(keyEndRaw, colon + 1);
      const valueLineIdx = keyRead.endLineIdx;
      const valueLineNo = valueLineIdx + 1;

      let value: YNode;
      if (valueStart < keyEndRaw.length && keyEndRaw[valueStart] !== '#') {
        // Parse optional anchor / tag before the inline value
        const props = readProps(keyEndRaw, valueStart, valueLineNo);
        if (atLineEnd(keyEndRaw, props.pos)) {
          // `key: &anchor` followed by block value on next line
          this.advanceLine(valueLineIdx + 1);
          const next = this.peekLine();
          let blockVal: YNode;
          if (next && isSeqLine(next.text) && next.indent >= indent) {
            blockVal = this.parseSeq(next.indent);
          } else if (next && next.indent > indent && !(next.indent === 0 && (isDocStart(next.text) || isDocEnd(next.text)))) {
            blockVal = this.parseBlockNodeAt(next, indent, props.tag);
          } else {
            blockVal = { kind: 'scalar', value: applyTagToPlain('', props.tag), line: valueLineNo };
          }
          value = this.registerAnchor(props.anchor, blockVal);
        } else {
          const valCh = keyEndRaw[props.pos];
          if (valCh === '[' || valCh === '{') {
            value = this.registerAnchor(props.anchor, this.parseFlowFrom(valueLineIdx, props.pos));
          } else if (valCh === '|' || valCh === '>') {
            this.lineIdx = valueLineIdx;
            this.overlay = null;
            value = this.registerAnchor(props.anchor, this.parseBlockScalar(keyEndRaw, props.pos, indent, valueLineNo));
          } else if (valCh === '*') {
            const { name, end } = readAliasName(keyEndRaw, props.pos, valueLineNo);
            if (!atLineEnd(keyEndRaw, end)) {
              throw new YamlError(`Unexpected content after alias at line ${valueLineNo}`);
            }
            this.advanceLine(valueLineIdx + 1);
            value = this.registerAnchor(props.anchor, this.resolveAlias(name, valueLineNo));
          } else if (valCh === '"' || valCh === "'") {
            const q = this.readQuotedScalar(valueLineIdx, props.pos, valCh);
            if (!atLineEnd(this.rawLines[q.endLineIdx], q.endCol)) {
              throw new YamlError(`Unexpected content at line ${q.endLineIdx + 1}`);
            }
            this.advanceLine(q.endLineIdx + 1);
            value = this.registerAnchor(props.anchor, q.value);
          } else {
            const seg = this.readPlainSegment(keyEndRaw, props.pos, valueLineNo, false);
            if (!atLineEnd(keyEndRaw, seg.end)) {
              throw new YamlError(`Unexpected content at line ${valueLineNo}: ${cur.text}`);
            }
            this.advanceLine(valueLineIdx + 1);
            const combined = this.readPlainContinuations(seg.raw, indent + 1, props.tag);
            value = this.registerAnchor(props.anchor, { kind: 'scalar', value: combined, line: valueLineNo });
          }
        }
      } else {
        this.advanceLine(valueLineIdx + 1);
        const next = this.peekLine();
        // A sequence value may sit at the key's own indentation (`- list:` / `  - item`).
        if (next && isSeqLine(next.text) && next.indent >= indent) {
          value = this.parseSeq(next.indent);
        } else if (next && next.indent > indent && !(next.indent === 0 && (isDocStart(next.text) || isDocEnd(next.text)))) {
          value = this.parseBlockNodeAt(next, indent);
        } else {
          value = { kind: 'scalar', value: null, line: cur.no };
        }
      }
      rawEntries.push({ key: keyRead.value, value });
      const after = this.peekLine();
      if (!after || after.indent !== indent || isSeqLine(after.text) || (after.indent === 0 && (isDocStart(after.text) || isDocEnd(after.text)))) {
        break;
      }
    }
    return { kind: 'map', entries: finalizeMapEntries(rawEntries, mapLine), line: mapLine };
  }
}

/** Parses a YAML 1.2 document into a lightweight AST (exported for unit testing). */
export function parseYaml(source: string): YNode | null {
  try {
    return new YamlReader(source).parseDocument();
  } catch (e) {
    if (e instanceof YamlError) throw new Error(e.message);
    throw e;
  }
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
