/**
 * Folds text before secret detection: the TypeScript twin of `crates/secret-store/src/fold.rs`.
 *
 * A detector that reads the raw characters is blind to a keyword with a zero-width space inside
 * (`pass`, U+200B, `word`), a soft hyphen, a bidi control, full-width letters or any other compatibility
 * form. `detectSecrets` therefore also reads a folded copy of the text: invisible and format characters
 * are dropped, the rest goes through NFKC, and spans found in the copy are mapped back onto the
 * original. The folded text only decides; what is stored, shown or sent stays the original.
 */

/**
 * Code point ranges that draw nothing (or only steer the layout of their neighbours): the Unicode `Cf`
 * class plus the soft hyphen, combining grapheme joiner, variation selectors, Hangul fillers and tag
 * characters. Keep in step with `is_invisible` in crates/secret-store/src/fold.rs.
 */
const INVISIBLE_RANGES: ReadonlyArray<readonly [number, number]> = [
  [0x00ad, 0x00ad], // soft hyphen
  [0x034f, 0x034f], // combining grapheme joiner
  [0x0600, 0x0605], // Arabic number signs
  [0x061c, 0x061c], // Arabic letter mark
  [0x06dd, 0x06dd],
  [0x070f, 0x070f],
  [0x0890, 0x0891],
  [0x08e2, 0x08e2],
  [0x115f, 0x1160], // Hangul fillers
  [0x17b4, 0x17b5], // Khmer inherent vowels
  [0x180b, 0x180f], // Mongolian variation selectors and vowel separator
  [0x200b, 0x200f], // zero-width space, joiners, direction marks
  [0x2028, 0x2029], // line and paragraph separators: never in the middle of a word
  [0x202a, 0x202e], // bidi embeddings and overrides
  [0x2060, 0x206f], // word joiner, invisible operators, isolates, deprecated controls
  [0x3164, 0x3164], // Hangul filler
  [0xfe00, 0xfe0f], // variation selectors
  [0xfeff, 0xfeff], // byte order mark / zero-width no-break space
  [0xffa0, 0xffa0], // halfwidth Hangul filler
  [0xfff9, 0xfffb], // interlinear annotation
  [0x110bd, 0x110bd],
  [0x110cd, 0x110cd],
  [0x13430, 0x1343f],
  [0x1bca0, 0x1bca3],
  [0x1d173, 0x1d17a],
  [0xe0000, 0xe007f], // tag characters
  [0xe0100, 0xe01ef] // supplementary variation selectors
];

/**
 * An ASCII control that splits a keyword (`pass`, VT, `word`) without being a separator of ordinary text:
 * everything below the space except tab, line feed and carriage return, plus DEL. Those three stay,
 * because dropping them would glue a value onto the next line. Keep in step with `is_dropped_control`
 * in crates/secret-store/src/fold.rs.
 */
function isDroppedControlCode(cp: number): boolean {
  return (cp < 0x20 && cp !== 0x09 && cp !== 0x0a && cp !== 0x0d) || cp === 0x7f;
}

/** A combining mark composes with the character before it, so the two are folded as one piece. */
const MARK = /^\p{M}$/u;

/** One stretch of the original that the folded text spells differently (UTF-16 offsets). */
interface Edit {
  normStart: number;
  normEnd: number;
  origStart: number;
  origEnd: number;
}

/** A folded copy of a text and the means to map its spans back onto the original. */
export interface Folded {
  /** The folded text a detector reads. */
  readonly text: string;
  /** Original offset of folded offset `at` (a span start). */
  start(at: number): number;
  /** Original offset one past folded span end `at` (exclusive). */
  end(at: number): number;
}

function isInvisibleCode(cp: number): boolean {
  if (cp < 0xad) return false;
  for (const [lo, hi] of INVISIBLE_RANGES) {
    if (cp >= lo && cp <= hi) return true;
  }
  return false;
}

/** True for a character that draws nothing: zero-width, soft hyphen, bidi control, variation selector... */
export function isInvisible(ch: string): boolean {
  return isInvisibleCode(ch.codePointAt(0) ?? 0);
}

/** True for a character the dropped copy leaves out: an invisible character or a keyword-splitting control. */
function isDropped(ch: string): boolean {
  const cp = ch.codePointAt(0) ?? 0;
  return isDroppedControlCode(cp) || isInvisibleCode(cp);
}

function hasInvisible(text: string): boolean {
  for (const ch of text) {
    if (isInvisible(ch)) return true;
  }
  return false;
}

function dropInvisible(text: string): string {
  let out = "";
  for (const ch of text) {
    if (!isInvisible(ch)) out += ch;
  }
  return out;
}

function build(text: string, invisibleAsSpace: boolean): Folded | null {
  // Plain ASCII without a keyword-splitting control has nothing to fold.
  let foldable = false;
  for (let k = 0; k < text.length; k++) {
    const c = text.charCodeAt(k);
    if (c >= 0x80 || isDroppedControlCode(c)) {
      foldable = true;
      break;
    }
  }
  if (!foldable) return null;
  let out = "";
  const edits: Edit[] = [];
  let i = 0;
  while (i < text.length) {
    // A run of plain ASCII is copied whole.
    let j = i;
    while (j < text.length && text.charCodeAt(j) < 0x80 && !isDroppedControlCode(text.charCodeAt(j))) j++;
    if (j > i) {
      out += text.slice(i, j);
      i = j;
      continue;
    }
    const first = String.fromCodePoint(text.codePointAt(i) as number);
    const start = i;
    let end = i + first.length;
    const normStart = out.length;
    if (isDropped(first)) {
      if (invisibleAsSpace) out += " ";
      edits.push({ normStart, normEnd: out.length, origStart: start, origEnd: end });
      i = end;
      continue;
    }
    while (end < text.length) {
      const next = String.fromCodePoint(text.codePointAt(end) as number);
      if (isDropped(next) || !MARK.test(next)) break;
      end += next.length;
    }
    const piece = text.slice(start, end);
    // (Compare before appending: slicing the growing string would flatten it on every piece.)
    const folded = dropInvisible(piece.normalize("NFKC"));
    out += folded;
    if (folded !== piece) {
      edits.push({ normStart, normEnd: normStart + folded.length, origStart: start, origEnd: end });
    }
    i = end;
  }
  if (edits.length === 0) return null;

  /** The edit that holds folded offset `at` (`edit`), or how many edits end at or before it (`before`). */
  const locate = (at: number): { edit: Edit } | { before: number } => {
    let lo = 0;
    let hi = edits.length;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (edits[mid].normEnd <= at) lo = mid + 1;
      else hi = mid;
    }
    const e = edits[lo];
    return e !== undefined && e.normStart <= at ? { edit: e } : { before: lo };
  };
  const shifted = (at: number, before: number): number =>
    before === 0 ? at : at - edits[before - 1].normEnd + edits[before - 1].origEnd;
  return {
    text: out,
    start(at) {
      const hit = locate(at);
      return "edit" in hit ? hit.edit.origStart : shifted(at, hit.before);
    },
    end(at) {
      if (at === 0) return this.start(0);
      const hit = locate(at - 1);
      return "edit" in hit ? hit.edit.origEnd : shifted(at - 1, hit.before) + 1;
    }
  };
}

/**
 * The folded copies of `text` worth scanning besides `text` itself: none for text that folding leaves
 * alone, otherwise one with invisible characters dropped and, when `text` has any, one with each turned
 * into a space (which reads a zero-width space between `password` and `is` as the space it stands for).
 */
export function foldedTexts(text: string): Folded[] {
  const dropped = build(text, false);
  if (dropped === null) return [];
  const spaced = hasInvisible(text) ? build(text, true) : null;
  return spaced === null ? [dropped] : [dropped, spaced];
}

/**
 * `text` with invisible characters dropped and compatibility forms folded, for the keyword masks that
 * work on plain text (`password: x`) and have no use for spans. Plain text comes back as it is.
 */
export function foldForRedaction(text: string): string {
  return foldedTexts(text)[0]?.text ?? text;
}
