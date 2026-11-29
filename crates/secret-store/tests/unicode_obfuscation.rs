//! Invisible characters and compatibility forms must not hide a credential
//! from any detector (see `crates/secret-store/src/fold.rs`), and ordinary
//! text in other scripts must not become a false positive.
//!
//! Keys are built at runtime: realistic literals stay out of the source tree.

use secret_store::{
    Redactor, SecretKind, detect_secrets, fold_for_detection, redact_candidates, scan_text,
    screen_inbound,
};

/// One bypass class: a name and how it spells `password`.
fn password_spellings() -> Vec<(&'static str, String)> {
    vec![
        ("plain", "password".into()),
        ("zero-width space", "pass\u{200B}word".into()),
        ("zero-width non-joiner", "pa\u{200C}ssw\u{200C}ord".into()),
        ("zero-width joiner", "p\u{200D}assword".into()),
        ("word joiner", "pass\u{2060}word".into()),
        ("byte order mark", "pass\u{FEFF}word".into()),
        ("soft hyphen", "pass\u{00AD}word".into()),
        ("left-to-right mark", "pass\u{200E}word".into()),
        ("bidi override", "\u{202E}pass\u{202C}word".into()),
        ("bidi isolate", "\u{2066}pass\u{2069}word".into()),
        ("combining grapheme joiner", "pass\u{034F}word".into()),
        ("variation selector", "pass\u{FE0F}word".into()),
        ("tag character", "pass\u{E0041}word".into()),
        ("line separator", "pass\u{2028}word".into()),
        ("paragraph separator", "pass\u{2029}word".into()),
        // ASCII-only text: nothing but a control character splits the word.
        ("NUL", "pass\u{0000}word".into()),
        ("backspace", "pass\u{0008}word".into()),
        ("vertical tab", "pass\u{000B}word".into()),
        ("form feed", "pass\u{000C}word".into()),
        ("escape", "pa\u{001B}ss\u{001B}word".into()),
        ("DEL", "pass\u{007F}word".into()),
        ("full-width letters", "ｐａｓｓｗｏｒｄ".into()),
        (
            "mathematical bold letters (NFKC)",
            "\u{1D429}\u{1D41A}\u{1D42C}\u{1D42C}\u{1D430}\u{1D428}\u{1D42B}\u{1D41D}".into(),
        ),
        ("upper case", "PASSWORD".into()),
        ("full-width upper case", "ＰＡＳＳＷＯＲＤ".into()),
        (
            "mixed invisible and full-width",
            "ｐａ\u{200B}ｓｓ\u{00AD}word".into(),
        ),
    ]
}

const PASSWORD_VALUE: &str = "Tr0ub4dor&3x!";

fn labelled(spelling: &str) -> String {
    format!("my {spelling}: {PASSWORD_VALUE}")
}

#[test]
fn labelled_password_is_found_whatever_the_label_hides() {
    for (class, spelling) in password_spellings() {
        let text = labelled(&spelling);
        let found = detect_secrets(&text);
        assert_eq!(found.len(), 1, "{class}: {found:?}");
        assert_eq!(found[0].kind, SecretKind::LabelledPassword, "{class}");
        assert_eq!(found[0].slice(&text), Some(PASSWORD_VALUE), "{class}");
        let cut = redact_candidates(&text, &found);
        assert!(!cut.contains(PASSWORD_VALUE), "{class}: {cut}");
        let screened = screen_inbound(&text).unwrap_or_else(|| panic!("{class}: not screened"));
        assert!(!screened.text.contains(PASSWORD_VALUE), "{class}");
    }
}

#[test]
fn label_value_separators_in_other_forms_still_match() {
    for sep in [
        "：",
        "\u{200B}:\u{200B} ",
        "\u{3000}:\u{3000}",
        "\u{00A0}=\u{00A0}",
        " is\u{200B} ",
        "\u{200B}is ",
    ] {
        let text = format!("password{sep}{PASSWORD_VALUE}");
        let found = detect_secrets(&text);
        assert_eq!(found.len(), 1, "{sep:?}: {found:?}");
        assert_eq!(found[0].slice(&text), Some(PASSWORD_VALUE), "{sep:?}");
    }
}

#[test]
fn a_hidden_character_inside_the_value_does_not_split_it() {
    let text = "password: Tr0ub4\u{200B}dor&\u{00AD}3x!";
    let found = detect_secrets(text);
    assert_eq!(found.len(), 1, "{found:?}");
    let cut = redact_candidates(text, &found);
    assert!(!cut.contains("Tr0ub4") && !cut.contains("3x!"), "{cut}");
}

fn key() -> String {
    format!("sk-ant-api03-{}", "A1b2C3d4E5".repeat(4))
}

/// The key with each bypass applied.
fn key_spellings() -> Vec<(&'static str, String)> {
    let k = key();
    vec![
        ("plain", k.clone()),
        (
            "zero-width space in prefix",
            k.replacen("sk", "s\u{200B}k", 1),
        ),
        (
            "zero-width space in body",
            format!("{}\u{200B}{}", &k[..20], &k[20..]),
        ),
        ("soft hyphen", format!("{}\u{00AD}{}", &k[..14], &k[14..])),
        ("bidi override around", format!("\u{202E}{k}\u{202C}")),
        ("byte order mark", format!("\u{FEFF}{k}")),
        (
            "full-width",
            k.chars()
                .map(|c| match c {
                    '!'..='~' => char::from_u32(u32::from(c) + 0xFEE0).unwrap(),
                    _ => c,
                })
                .collect(),
        ),
    ]
}

#[test]
fn known_key_shapes_are_found_whatever_hides_them() {
    for (class, k) in key_spellings() {
        let text = format!("use {k} for it");
        let found = detect_secrets(&text);
        assert_eq!(found.len(), 1, "{class}: {found:?}");
        let value = found[0].slice(&text).unwrap();
        assert!(
            value.chars().filter(|c| c.is_alphanumeric()).count() >= 30,
            "{class}: span too short: {value:?}"
        );
        let cut = redact_candidates(&text, &found);
        assert!(
            cut.starts_with("use ") && cut.ends_with(" for it"),
            "{class}: {cut}"
        );
        assert!(
            !cut.contains("A1b2") && !cut.contains("C3d4"),
            "{class}: {cut}"
        );
        assert!(
            !cut.contains("sk-") && !cut.contains("ｓｋ"),
            "{class}: {cut}"
        );
    }
}

#[test]
fn scan_text_finds_a_hidden_gitleaks_rule_key() {
    let token = format!("ghp_{}", "aB3dE6gH9jK2mN5pQ8sT1vW4yZ7bC0eF3hJ6");
    for (class, t) in [
        ("plain", token.clone()),
        ("zero-width space", token.replacen("gh", "g\u{200B}h", 1)),
        (
            "soft hyphen",
            format!("{}\u{00AD}{}", &token[..12], &token[12..]),
        ),
        ("bidi override", format!("\u{202E}{token}")),
        ("full-width prefix", token.replacen("ghp_", "ｇｈｐ＿", 1)),
    ] {
        let text = format!("token {t} end");
        let found = scan_text(&text);
        assert_eq!(found.len(), 1, "{class}: {found:?}");
        assert!(!text[found[0].span()].contains(' '), "{class}");
        // An invisible character right before the key is left out of the span.
        let before = text[..found[0].start].trim_end_matches(secret_store::is_invisible);
        assert!(before.ends_with(' '), "{class}");
        assert!(text[found[0].end..].starts_with(" end"), "{class}");
    }
}

#[test]
fn the_redactor_masks_known_values_and_shapes_behind_hidden_characters() {
    let mut r = Redactor::new();
    r.add_secret("correct-horse-battery");
    for (class, v) in [
        ("zero-width space", "correct-horse\u{200B}-battery"),
        ("soft hyphen", "cor\u{00AD}rect-horse-battery"),
        ("bidi override", "\u{202E}correct-horse-battery\u{202C}"),
        ("full-width", "ｃｏｒｒｅｃｔ－ｈｏｒｓｅ－ｂａｔｔｅｒｙ"),
    ] {
        let text = format!("x {v} y");
        assert!(r.contains_secret(&text), "{class}");
        let out = r.redact(&text);
        assert!(
            out.starts_with("x ") && out.ends_with(" y"),
            "{class}: {out}"
        );
        assert!(out.contains("[REDACTED]"), "{class}: {out}");
        assert!(
            !out.contains("horse") && !out.contains("ｈｏｒｓｅ"),
            "{class}: {out}"
        );
    }
    // A shape (no registered value) is found through the same folding.
    let none = Redactor::new();
    for (class, k) in key_spellings() {
        let text = format!("k={k}!");
        assert!(none.contains_secret(&text), "{class}");
        let out = none.redact(&text);
        assert!(out.contains("[REDACTED]"), "{class}: {out}");
        assert!(
            !out.contains("A1b2") && !out.contains("C3d4"),
            "{class}: {out}"
        );
    }
}

#[test]
fn ordinary_text_in_other_scripts_is_not_a_secret() {
    let r = Redactor::new();
    for text in [
        "Merhaba, şifre değiştirme ekranı nerede? İstanbul'da ÇĞİÖŞÜ çğıöşü.",
        "Parolamı unuttum, yardım eder misin?",
        "密码设置在哪里？请告诉我。你好，世界",
        "パスワードを変更したい。こんにちは",
        "비밀번호를 바꾸고 싶어요",
        "Wie ändere ich mein Passwort? Größe, Straße",
        "Привет, мир! Как дела?",
        "emoji 😀🎉 and flags 🇹🇷 and a family 👨‍👩‍👧 (zero-width joiners inside)",
        "naïve café — résumé",
        "ｆｕｌｌ ｗｉｄｔｈ ｔｅｘｔ ｏｎｌｙ and ligature ﬁnal ﬂow",
        "zero\u{200B}width space in a plain sentence, soft\u{00AD}hyphen too",
        "\u{202E}reversed\u{202C} display text",
        "password reset page, token ring network",
    ] {
        assert!(detect_secrets(text).is_empty(), "{text}");
        assert!(screen_inbound(text).is_none(), "{text}");
        assert!(scan_text(text).is_empty(), "{text}");
        assert!(!r.contains_secret(text), "{text}");
        assert_eq!(r.redact(text), text, "{text}");
    }
}

/// Ordinary ASCII text with line breaks and tabs is folded now (a control
/// character can split a keyword), so it must still come out clean.
#[test]
fn ordinary_multi_line_and_tab_separated_text_is_not_a_secret() {
    let r = Redactor::new();
    for text in [
        "Hello,\nthe build finished.\nPlease check the logs\nand reply when done.\n",
        "Hello,\r\nthe build finished.\r\nSee you at the pass\r\nword list review.\r\n",
        "name\temail\tcity\nAda\tada@example.com\tParis\nGrace\tgrace@example.com\tNYC\n",
        "pass\tword\tlist\ttoken\tring\nthe password\n\nreset page\n",
        "fn main() {\n\tlet token_ring = 1;\n\tprintln!(\"hi\");\n}\n",
        "a line\u{2028}and another\u{2029}and a third",
        "id\tstatus\n1\tok\n2\tfailed\n",
    ] {
        assert!(detect_secrets(text).is_empty(), "{text:?}");
        assert!(screen_inbound(text).is_none(), "{text:?}");
        assert!(scan_text(text).is_empty(), "{text:?}");
        assert!(!r.contains_secret(text), "{text:?}");
        assert_eq!(r.redact(text), text, "{text:?}");
    }
}

/// A secret on its own line in a multi-line text is masked and nothing around
/// it is touched.
#[test]
fn a_labelled_password_inside_multi_line_text_is_masked_alone() {
    let text = format!("Hi,\nthe pass\u{000B}word: {PASSWORD_VALUE}\nthanks\n");
    let found = detect_secrets(&text);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].slice(&text), Some(PASSWORD_VALUE));
    let cut = redact_candidates(&text, &found);
    assert!(cut.starts_with("Hi,\nthe pass\u{000B}word: "), "{cut}");
    assert!(cut.ends_with("\nthanks\n"), "{cut}");
}

#[test]
fn fold_for_detection_is_empty_for_text_it_leaves_alone() {
    for text in ["plain", "Şifre 密码 😀 café", ""] {
        assert!(fold_for_detection(text).is_empty(), "{text}");
    }
    assert_eq!(fold_for_detection("a\u{200B}b"), vec!["ab", "a b"]);
    // ASCII with a control character is folded: the control is dropped.
    assert_eq!(fold_for_detection("pass\u{000B}word"), vec!["password"]);
    // Tab, line feed and carriage return are ordinary separators: kept.
    assert_eq!(fold_for_detection("a\tb\nc\r\n"), Vec::<String>::new());
}
