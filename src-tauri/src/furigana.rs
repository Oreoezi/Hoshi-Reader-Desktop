// Furigana distribution adapted from Yomitan's japanese.js (GPL-3.0-or-later).
// Copyright (C) 2024-2026 Yomitan Authors.
// https://github.com/yomidevs/yomitan/blob/ee81f8dcf13e985bb4d7961009fb49a764b4d924/ext/js/language/ja/japanese.js

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Segment {
    pub text: String,
    pub reading: String,
}

impl Segment {
    fn new(text: &[char], reading: &[char]) -> Self {
        Self {
            text: text.iter().collect(),
            reading: reading.iter().collect(),
        }
    }
}

#[derive(Default)]
pub(crate) struct Rendered {
    pub html: String,
    pub plain: String,
}

#[derive(Clone)]
pub(crate) struct Term {
    pub expression: String,
    pub reading: String,
    pub source: String,
}

fn hiragana(text: &str) -> Vec<char> {
    let mut result = Vec::new();
    for character in text.chars() {
        let normalized = match character {
            'ー' => result.last().and_then(|previous| {
                [
                    ('あ', "ぁあかがさざただなはばぱまゃやらゎわヵ"),
                    ('い', "ぃいきぎしじちぢにひびぴみりゐ"),
                    (
                        'う',
                        "ぅうくぐすずっつづぬふぶぷむゅゆるゔぉおこごそぞとどほぼぽもょよろを",
                    ),
                    ('え', "ぇえけげせぜてでねへべぺめれゑヶ"),
                ]
                .into_iter()
                .find_map(|(vowel, kana)| kana.contains(*previous).then_some(vowel))
            }),
            'ァ'..='ヴ' => char::from_u32(character as u32 - 0x60),
            _ => None,
        };
        result.push(normalized.unwrap_or(character));
    }
    result
}

fn is_kana(character: char) -> bool {
    matches!(character, '\u{3040}'..='\u{309f}' | '\u{30a0}'..='\u{30ff}')
}

fn segmentize(
    reading: &[char],
    normalized: &[char],
    groups: &[Vec<char>],
    budget: &mut usize,
) -> Option<Vec<Segment>> {
    if *budget == 0 {
        return None;
    }
    *budget -= 1;
    let Some((text, rest)) = groups.split_first() else {
        return reading.is_empty().then(Vec::new);
    };
    if is_kana(text[0]) {
        if !normalized.starts_with(&hiragana(&text.iter().collect::<String>())) {
            return None;
        }
        let mut segments = Vec::new();
        let mut start = 0;
        while start < text.len() {
            let same = text[start] == reading[start];
            let mut end = start + 1;
            while end < text.len() && (text[end] == reading[end]) == same {
                end += 1;
            }
            segments.push(Segment::new(
                &text[start..end],
                if same { &[] } else { &reading[start..end] },
            ));
            start = end;
        }
        segments.extend(segmentize(
            &reading[text.len()..],
            &normalized[text.len()..],
            rest,
            budget,
        )?);
        return Some(segments);
    }

    let mut result = None;
    for length in (text.len()..=reading.len()).rev() {
        if let Some(mut tail) = segmentize(&reading[length..], &normalized[length..], rest, budget)
        {
            if result.is_some() {
                // An ambiguous split gets one ruby for the whole expression instead.
                return None;
            }
            tail.insert(0, Segment::new(text, &reading[..length]));
            result = Some(tail);
        }
        if *budget == 0 {
            return None;
        }
        if rest.is_empty() {
            break;
        }
    }
    result
}

pub(crate) fn distribute(expression: &str, reading: &str) -> Vec<Segment> {
    let text: Vec<char> = expression.chars().collect();
    let reading_chars: Vec<char> = reading.chars().collect();
    if reading.is_empty() || expression == reading {
        return vec![Segment::new(&text, &[])];
    }
    let mut groups: Vec<Vec<char>> = Vec::new();
    for character in &text {
        if let Some(group) = groups.last_mut()
            && is_kana(group[0]) == is_kana(*character)
        {
            group.push(*character);
        } else {
            groups.push(vec![*character]);
        }
    }
    if groups.len() <= 64
        && reading_chars.len() <= 256
        && let Some(segments) = segmentize(&reading_chars, &hiragana(reading), &groups, &mut 4096)
    {
        return segments;
    }
    vec![Segment::new(&text, &reading_chars)]
}

pub(crate) fn inflected(expression: &str, reading: &str, source: &str) -> Vec<Segment> {
    let term = hiragana(expression);
    let normalized_reading = hiragana(reading);
    let normalized_source = hiragana(source);
    let common =
        |left: &[char], right: &[char]| left.iter().zip(right).take_while(|(a, b)| a == b).count();
    let mut stem = common(&term, &normalized_source);
    let reading_stem = common(&normalized_reading, &normalized_source);
    let source: Vec<char> = source.chars().collect();
    let mut main: Vec<char> = expression.chars().collect();
    let mut reading: Vec<char> = reading.chars().collect();
    if reading_stem > 0 && reading_stem >= stem {
        main = reading.clone();
        stem = reading_stem;
        reading.splice(..stem, source[..stem].iter().copied());
    }
    let mut segments = Vec::new();
    if stem > 0 {
        main.splice(..stem, source[..stem].iter().copied());
        let mut consumed = 0;
        for segment in distribute(
            &main.iter().collect::<String>(),
            &reading.iter().collect::<String>(),
        ) {
            let start = consumed;
            consumed += segment.text.chars().count();
            if consumed <= stem {
                segments.push(segment);
            } else {
                if start < stem {
                    segments.push(Segment::new(&main[start..stem], &[]));
                }
                break;
            }
        }
    }
    if stem < source.len() {
        if let Some(last) = segments.last_mut()
            && last.reading.is_empty()
        {
            last.text.extend(&source[stem..]);
        } else {
            segments.push(Segment::new(&source[stem..], &[]));
        }
    }
    segments
}

pub(crate) fn escape_html(text: &str) -> String {
    let mut result = String::new();
    for character in text.chars() {
        match character {
            '&' => result.push_str("&amp;"),
            '<' => result.push_str("&lt;"),
            '>' => result.push_str("&gt;"),
            '"' => result.push_str("&quot;"),
            '\'' => result.push_str("&#39;"),
            _ => result.push(character),
        }
    }
    result
}

pub(crate) fn render(segments: &[Segment]) -> Rendered {
    let mut result = Rendered::default();
    for segment in segments {
        let text = escape_html(&segment.text);
        if segment.reading.is_empty() {
            result.html.push_str(&text);
            result.plain.push_str(&text);
        } else {
            let reading = escape_html(&segment.reading);
            result
                .html
                .push_str(&format!("<ruby><rb>{text}</rb><rt>{reading}</rt></ruby>"));
            if !result.plain.is_empty() && !result.plain.ends_with(char::is_whitespace) {
                result.plain.push(' ');
            }
            result.plain.push_str(&format!("{text}[{reading}]"));
        }
    }
    result
}

fn scan(text: &str, lookup: &mut impl FnMut(&str) -> Option<Term>) -> Vec<Segment> {
    let mut remaining = text;
    let mut segments: Vec<Segment> = Vec::new();
    while !remaining.is_empty() {
        if let Some(term) = lookup(remaining)
            && !term.source.is_empty()
            && remaining.starts_with(&term.source)
        {
            segments.extend(inflected(&term.expression, &term.reading, &term.source));
            remaining = &remaining[term.source.len()..];
        } else {
            let character = remaining.chars().next().unwrap();
            if let Some(last) = segments.last_mut()
                && last.reading.is_empty()
            {
                last.text.push(character);
            } else {
                segments.push(Segment {
                    text: character.to_string(),
                    reading: String::new(),
                });
            }
            remaining = &remaining[character.len_utf8()..];
        }
    }
    segments
}

pub(crate) fn sentence(
    prefix: &str,
    body: &str,
    suffix: &str,
    expression: &str,
    reading: &str,
    mut lookup: impl FnMut(&str) -> Option<Term>,
) -> Rendered {
    let prefix = render(&scan(prefix, &mut lookup));
    let suffix = render(&scan(suffix, &mut lookup));
    if body.is_empty() {
        return Rendered {
            html: prefix.html + &suffix.html,
            plain: prefix.plain + &suffix.plain,
        };
    }
    // Preserve the reading the user actually selected, not a homograph's first result.
    let body = render(&inflected(expression, reading, body));
    Rendered {
        html: format!("{}<b>{}</b>{}", prefix.html, body.html, suffix.html),
        plain: format!("{}<b>{}</b>{}", prefix.plain, body.plain, suffix.plain),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_ruby_splits_okurigana() {
        let result = render(&distribute("食べる", "たべる"));
        assert_eq!(result.html, "<ruby><rb>食</rb><rt>た</rt></ruby>べる");
        assert_eq!(result.plain, "食[た]べる");
    }

    #[test]
    fn yomitan_inflection_cases() {
        for (expression, reading, source, expected) in [
            (
                "美味しい",
                "おいしい",
                "美味しかた",
                "<ruby><rb>美味</rb><rt>おい</rt></ruby>しかた",
            ),
            (
                "食べる",
                "たべる",
                "食べた",
                "<ruby><rb>食</rb><rt>た</rt></ruby>べた",
            ),
            ("迄に", "までに", "までに", "までに"),
            ("行う", "おこなう", "おこなわなかった", "おこなわなかった"),
            ("いい", "いい", "イイ", "イイ"),
            (
                "否か",
                "いなか",
                "否カ",
                "<ruby><rb>否</rb><rt>いな</rt></ruby><ruby><rb>カ</rb><rt>か</rt></ruby>",
            ),
        ] {
            let segments = inflected(expression, reading, source);
            assert_eq!(
                segments.iter().map(|s| s.text.as_str()).collect::<String>(),
                source
            );
            assert_eq!(render(&segments).html, expected);
        }
    }

    #[test]
    fn escapes_dictionary_and_source_html() {
        assert_eq!(
            render(&distribute("<&", "\"'>")).html,
            "<ruby><rb>&lt;&amp;</rb><rt>&quot;&#39;&gt;</rt></ruby>"
        );
    }

    #[test]
    fn keeps_unknown_text_emoji_and_whitespace() {
        let text = " 🙂 <未知>\nABC & カタカナ ";
        assert_eq!(render(&scan(text, &mut |_| None)).html, escape_html(text));
    }

    #[test]
    fn sentence_scans_context_and_uses_selected_reading() {
        let result = sentence("学校で", "行った", "。", "行く", "いく", |text| {
            text.starts_with("学校").then(|| Term {
                expression: "学校".into(),
                reading: "がっこう".into(),
                source: "学校".into(),
            })
        });
        assert_eq!(
            result.html,
            "<ruby><rb>学校</rb><rt>がっこう</rt></ruby>で<b><ruby><rb>行</rb><rt>い</rt></ruby>った</b>。"
        );
    }

    #[test]
    fn missing_dictionaries_still_annotates_selected_word() {
        let result = sentence("私は", "食べた", "。", "食べる", "たべる", |_| None);
        assert_eq!(
            result.html,
            "私は<b><ruby><rb>食</rb><rt>た</rt></ruby>べた</b>。"
        );
    }

    #[test]
    fn invalid_lookup_does_not_drop_text_or_loop() {
        for source in ["", "different"] {
            let segments = scan("日本語🙂", &mut |_| {
                Some(Term {
                    expression: "日本語".into(),
                    reading: "にほんご".into(),
                    source: source.into(),
                })
            });
            assert_eq!(render(&segments).html, "日本語🙂");
        }
    }

    #[test]
    fn empty_reading_has_no_ruby() {
        assert_eq!(render(&distribute("かな", "")).html, "かな");
    }
}
