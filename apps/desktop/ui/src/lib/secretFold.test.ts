import assert from "node:assert/strict";
import { test } from "node:test";
import { detectSecrets, removeSecrets } from "./secretDetect.ts";
import { foldedTexts, foldForRedaction, isInvisible } from "./secretFold.ts";
import { redactDetails } from "./redactDetails.ts";
import { scrubText } from "./runReport.ts";

// Hidden characters are written as escapes so this file shows what it tests.
const ZWSP = "\u{200B}";
const SHY = "\u{00AD}";
const BOM = "\u{FEFF}";
const RLO = "\u{202E}";
const PDF = "\u{202C}";

const PASSWORD_VALUE = "Tr0ub4dor&3x!";
const alnum = (n: number) => "aB3dE5gH7jK9mN1pQ2rS4tU6vW8xY0z".repeat(3).slice(0, n);
const KEY = "sk-" + alnum(30);

/** Each bypass class: a name and how it spells `password`. */
const PASSWORD_SPELLINGS: Array<[string, string]> = [
  ["plain", "password"],
  ["zero-width space", `pass${ZWSP}word`],
  ["zero-width non-joiner", "pa\u{200C}ssw\u{200C}ord"],
  ["zero-width joiner", "p\u{200D}assword"],
  ["word joiner", "pass\u{2060}word"],
  ["byte order mark", `pass${BOM}word`],
  ["soft hyphen", `pass${SHY}word`],
  ["direction mark", "pass\u{200E}word"],
  ["bidi override", `${RLO}pass${PDF}word`],
  ["bidi isolate", "\u{2066}pass\u{2069}word"],
  ["combining grapheme joiner", "pass\u{034F}word"],
  ["variation selector", "pass\u{FE0F}word"],
  ["tag character", "pass\u{E0041}word"],
  ["line separator", "pass\u{2028}word"],
  ["paragraph separator", "pass\u{2029}word"],
  // ASCII-only text: nothing but a control character splits the word.
  ["NUL", "pass\u{0000}word"],
  ["backspace", "pass\u{0008}word"],
  ["vertical tab", "pass\u{000B}word"],
  ["form feed", "pass\u{000C}word"],
  ["escape", "pa\u{001B}ss\u{001B}word"],
  ["DEL", "pass\u{007F}word"],
  ["full-width letters", "ｐａｓｓｗｏｒｄ"],
  ["mathematical bold letters (NFKC)", "\u{1D429}\u{1D41A}\u{1D42C}\u{1D42C}\u{1D430}\u{1D428}\u{1D42B}\u{1D41D}"],
  ["upper case", "PASSWORD"],
  ["full-width upper case", "ＰＡＳＳＷＯＲＤ"],
  ["mixed", `ｐａ${ZWSP}ｓｓ${SHY}word`]
];

test("a labelled password is found whatever the label hides, with the exact span", () => {
  for (const [name, spelling] of PASSWORD_SPELLINGS) {
    const text = `my ${spelling}: ${PASSWORD_VALUE}`;
    const found = detectSecrets(text);
    assert.equal(found.length, 1, `${name}: ${JSON.stringify(found)}`);
    assert.equal(found[0].kind, "labelled_password", name);
    assert.equal(text.slice(found[0].start, found[0].end), PASSWORD_VALUE, name);
    assert.ok(!removeSecrets(text, found).includes(PASSWORD_VALUE), name);
  }
});

test("separators between label and value in other forms still match", () => {
  for (const sep of ["：", `${ZWSP}:${ZWSP} `, "\u{3000}:\u{3000}", "\u{00A0}=\u{00A0}", ` is${ZWSP} `, `${ZWSP}is `]) {
    const text = `password${sep}${PASSWORD_VALUE}`;
    const found = detectSecrets(text);
    assert.equal(found.length, 1, JSON.stringify(sep));
    assert.equal(text.slice(found[0].start, found[0].end), PASSWORD_VALUE, JSON.stringify(sep));
  }
});

test("a hidden character inside the value does not split it", () => {
  const text = `password: Tr0ub4${ZWSP}dor&${SHY}3x!`;
  const found = detectSecrets(text);
  assert.equal(found.length, 1);
  assert.equal(text.slice(found[0].start, found[0].end), text.slice("password: ".length));
});

test("a known key shape is found whatever hides it, with a span over the whole key", () => {
  const fullWidth = [...KEY].map((c) => (c >= "!" && c <= "~" ? String.fromCodePoint(c.charCodeAt(0) + 0xfee0) : c)).join("");
  const spellings: Array<[string, string]> = [
    ["plain", KEY],
    ["zero-width space in the prefix", KEY.replace("sk", `s${ZWSP}k`)],
    ["zero-width space in the body", `${KEY.slice(0, 20)}${ZWSP}${KEY.slice(20)}`],
    ["soft hyphen", `${KEY.slice(0, 14)}${SHY}${KEY.slice(14)}`],
    ["byte order mark inside", `${KEY.slice(0, 5)}${BOM}${KEY.slice(5)}`],
    ["full-width", fullWidth]
  ];
  for (const [name, key] of spellings) {
    const text = `use ${key} for it`;
    const found = detectSecrets(text);
    assert.equal(found.length, 1, `${name}: ${JSON.stringify(found)}`);
    assert.equal(found[0].kind, "openai_style_key", name);
    assert.equal(text.slice(found[0].start, found[0].end), key, name);
    assert.equal(removeSecrets(text, found), "use  for it", name);
  }
  // A leading bidi override is left out of the span, the key is not.
  const text = `use ${RLO}${KEY}${PDF} for it`;
  const found = detectSecrets(text);
  assert.equal(found.length, 1);
  assert.equal(text.slice(found[0].start, found[0].end), KEY);
});

test("a card number behind a hidden character or in full-width digits is found", () => {
  for (const text of [`card 4111${ZWSP} 1111 1111 1111`, "card ４１１１ １１１１ １１１１ １１１１"]) {
    const found = detectSecrets(text);
    assert.equal(found.length, 1, text);
    assert.equal(found[0].kind, "payment_card", text);
  }
});

test("ordinary text in other scripts is not a secret and is not copied", () => {
  for (const text of [
    "Merhaba, şifre değiştirme ekranı nerede? İstanbul'da ÇĞİÖŞÜ çğıöşü.",
    "Parolamı unuttum, yardım eder misin?",
    "密码设置在哪里？请告诉我。你好，世界",
    "パスワードを変更したい。こんにちは",
    "비밀번호를 바꾸고 싶어요",
    "Привет, мир! Как дела?",
    "emoji 😀🎉 and a family \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} (joiners inside) and a flag 🇹🇷",
    "naïve café résumé, Straße",
    "ｆｕｌｌ ｗｉｄｔｈ ｔｅｘｔ and ligature ﬁnal ﬂow",
    `zero${ZWSP}width space and soft${SHY}hyphen in a sentence`,
    `${RLO}reversed${PDF} display text`,
    "password reset page, token ring network"
  ]) {
    assert.deepEqual(detectSecrets(text), [], text);
  }
  // Text that folding leaves alone is not folded at all.
  assert.deepEqual(foldedTexts("plain ascii"), []);
  assert.deepEqual(foldedTexts("Şifre 密码 😀 café"), []);
});

test("folding drops invisible characters, turns them into spaces, and maps spans back", () => {
  const text = `né${ZWSP} ｓｋ-${ZWSP}abc ${RLO}end`;
  const [dropped, spaced] = foldedTexts(text);
  assert.equal(dropped.text, "né sk-abc end");
  assert.equal(spaced.text, "né  sk- abc  end");
  const at = dropped.text.indexOf("sk-abc");
  assert.equal(text.slice(dropped.start(at), dropped.end(at + 6)), `ｓｋ-${ZWSP}abc`);
  const e = dropped.text.indexOf("end");
  assert.equal(text.slice(dropped.start(e), dropped.end(e + 3)), "end");
  assert.equal(text.slice(dropped.start(0), dropped.end(1)), "n");
  // Offsets right after dropped characters skip them.
  const hidden = `a${ZWSP}${ZWSP}bc`;
  const [t] = foldedTexts(hidden);
  assert.equal(t.text, "abc");
  assert.equal(hidden.slice(t.start(1), t.end(3)), "bc");
  assert.equal(hidden.slice(t.start(0), t.end(2)), `a${ZWSP}${ZWSP}b`);
  // An expansion is covered whole.
  const [kg] = foldedTexts("x ㎏ y");
  assert.equal(kg.text, "x kg y");
  assert.equal("x ㎏ y".slice(kg.start(3), kg.end(4)), "㎏");
});

test("ordinary multi-line and tab-separated text is not a secret and is not copied", () => {
  for (const text of [
    "Hello,\nthe build finished.\nPlease check the logs\nand reply when done.\n",
    "Hello,\r\nthe build finished.\r\nSee you at the pass\r\nword list review.\r\n",
    "name\temail\tcity\nAda\tada@example.com\tParis\nGrace\tgrace@example.com\tNYC\n",
    "pass\tword\tlist\ttoken\tring\nthe password\n\nreset page\n",
    "fn main() {\n\tlet token_ring = 1;\n}\n"
  ]) {
    assert.deepEqual(detectSecrets(text), [], JSON.stringify(text));
    assert.deepEqual(foldedTexts(text), [], JSON.stringify(text));
  }
  // A real control is dropped and the value stays cut at the line end.
  const text = `Hi,\nthe pass\u{000B}word: ${PASSWORD_VALUE}\nthanks\n`;
  const found = detectSecrets(text);
  assert.equal(found.length, 1, JSON.stringify(found));
  assert.equal(text.slice(found[0].start, found[0].end), PASSWORD_VALUE);
  const [dropped] = foldedTexts("a\u{000B}b\tc");
  assert.equal(dropped.text, "ab\tc");
});

test("isInvisible knows the format characters", () => {
  for (const c of [ZWSP, "\u{200D}", SHY, RLO, "\u{2066}", BOM, "\u{2060}", "\u{FE0F}", "\u{E0041}", "\u{2028}", "\u{2029}"]) {
    assert.ok(isInvisible(c), JSON.stringify(c));
  }
  for (const c of ["a", " ", "ş", "中", "😀", "-"]) assert.ok(!isInvisible(c), c);
});

test("the display scrubbers see through hidden characters too", () => {
  for (const spelling of [`pass${ZWSP}word`, "ｔｏｋｅｎ", `api${SHY}_key`]) {
    const raw = `failed: ${spelling}: swordfish42 end`;
    assert.ok(!redactDetails(raw).includes("swordfish42"), raw);
    assert.ok(!scrubText(raw).includes("swordfish42"), raw);
  }
  assert.ok(!redactDetails(`use s${ZWSP}k-${alnum(30)} here`).includes(alnum(30)));
  assert.equal(foldForRedaction("plain"), "plain");
  assert.equal(redactDetails("Türkçe 中文 😀"), "Türkçe 中文 😀");
});
