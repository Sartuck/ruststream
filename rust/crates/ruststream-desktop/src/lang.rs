//! App translations. Shared widgets pass their text through `t`; what the table lacks stays English.
use std::cell::RefCell;
use std::collections::HashMap;

/// One text per line: English, then the languages in the order of `LANGUAGES`. `#` stands for a number.
const TABLE: &str = include_str!("../lang.txt");
/// Code and own name, without English.
pub const LANGUAGES: [(&str, &str); 4] = [("es", "Español"), ("fr", "Français"), ("de", "Deutsch"), ("pt", "Português")];

thread_local!(static TEXTS: RefCell<HashMap<&'static str, &'static str>> = RefCell::default());

pub fn select(code: &str) {
    let column = LANGUAGES.iter().position(|(c, _)| *c == code).map(|i| i + 1);
    let texts = column.map_or_else(HashMap::new, |i| {
        TABLE.lines().filter_map(|l| Some((l.split('|').next()?, l.split('|').nth(i)?))).collect()
    });
    TEXTS.set(texts);
}

pub fn t(text: &str) -> String {
    TEXTS.with_borrow(|texts| {
        if texts.is_empty() {
            return text.to_string();
        }
        text.split('\n').map(|line| find(texts, line)).collect::<Vec<_>>().join("\n")
    })
}

fn find(texts: &HashMap<&str, &str>, line: &str) -> String {
    if let Some(found) = texts.get(line) {
        return found.to_string();
    }
    // "Season 2" is listed as "Season #".
    let mut key = String::new();
    let mut numbers: Vec<String> = Vec::new();
    for c in line.chars() {
        if !c.is_ascii_digit() {
            key.push(c);
        } else if key.ends_with('#') && !numbers.is_empty() {
            numbers.last_mut().unwrap().push(c);
        } else {
            key.push('#');
            numbers.push(c.into());
        }
    }
    match texts.get(key.as_str()) {
        Some(found) if !numbers.is_empty() => numbers.iter().fold(found.to_string(), |s, n| s.replacen('#', n, 1)),
        _ => line.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_is_complete_and_translates_a_text_the_app_shows() {
        let sources = [
            include_str!("ext.rs"),
            include_str!("main.rs"),
            include_str!("../ui/app.slint"),
            include_str!("../ui/dialogs.slint"),
            include_str!("../ui/player.slint"),
            include_str!("../ui/widgets.slint"),
        ]
        .concat();
        let mut seen = std::collections::HashSet::new();
        for line in TABLE.lines() {
            let cells: Vec<&str> = line.split('|').collect();
            assert_eq!(cells.len(), LANGUAGES.len() + 1, "{line}");
            assert!(seen.insert(cells[0]), "twice: {line}");
            let numbers = |s: &str| s.matches('#').count();
            assert!(cells.iter().all(|c| !c.trim().is_empty() && numbers(c) == numbers(cells[0])), "{line}");
            if numbers(cells[0]) == 0 {
                assert!(sources.contains(&format!("\"{}\"", cells[0])), "not in the app: {}", cells[0]);
            }
        }
    }

    #[test]
    fn finds_texts_numbers_and_lines() {
        select("es");
        assert_eq!(t("Library"), "Biblioteca");
        assert_eq!(t("Season 12"), "Temporada 12");
        assert_eq!(t("Download Failed\nHTTP 403"), "Error en la descarga\nHTTP 403");
        assert_eq!(t("Some Show 2"), "Some Show 2");
        select("en");
        assert_eq!(t("Library"), "Library");
    }
}
