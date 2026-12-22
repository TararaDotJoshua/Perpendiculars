//! Names as the guest sees them, and as they are on the Mac.
//!
//! Windows allows fewer characters than the Mac does. Like Services for Macintosh and the Mac's
//! own client, we show the others as characters that have no meaning in Unicode.

use crate::status::Status;
use crate::wire::{Result, text};
use std::ffi::OsString;
use unicode_normalization::UnicodeNormalization;

/// Stands for the control character 0. It is never used, but the ones that follow it are.
const CONTROL: u32 = 0xf000;

/// What stands for the characters that Windows does not allow.
const STAND_INS: [(char, char); 8] = [
    ('"', '\u{f020}'),
    ('*', '\u{f021}'),
    (':', '\u{f022}'),
    ('<', '\u{f023}'),
    ('>', '\u{f024}'),
    ('?', '\u{f025}'),
    ('\\', '\u{f026}'),
    ('|', '\u{f027}'),
];
/// Windows drops these at the end of a name.
const LAST: [(char, char); 2] = [(' ', '\u{f028}'), ('.', '\u{f029}')];

/// How deep folders can be in each other.
const MAX_DEPTH: usize = 200;

fn stand_in(character: char) -> char {
    if matches!(character, '\x01'..='\x1f') {
        return char::from_u32(CONTROL + character as u32).unwrap_or(character);
    }
    let found = STAND_INS.iter().find(|(from, _)| *from == character);
    found.map_or(character, |(_, to)| *to)
}

/// The name of a file for the guest. Programs there expect accents to be part of the letters.
pub fn to_guest(name: &str) -> String {
    let mut name: String = name.nfc().map(stand_in).collect();
    let last = name.pop();
    let found = LAST.iter().find(|(from, _)| Some(*from) == last);
    name.extend(found.map(|(_, to)| *to).or(last));
    name
}

/// The name on the Mac for one that the guest uses.
fn from_guest(name: &str) -> Result<String> {
    let original = |character| {
        if let '\u{f001}'..='\u{f01f}' = character {
            return char::from_u32(character as u32 - CONTROL);
        }
        let mut stand_ins = STAND_INS.iter().chain(&LAST);
        if let Some((from, _)) = stand_ins.find(|(_, to)| *to == character) {
            return Some(*from);
        }
        let is_forbidden = character == '/'
            || character < ' '
            || STAND_INS.iter().any(|(from, _)| *from == character);
        (!is_forbidden).then_some(character)
    };
    let name: Option<String> = name.chars().map(original).collect();
    // Has to come last, because the dots can have been stand-ins.
    name.filter(|name| !matches!(&name[..], "" | "." | ".."))
        .ok_or(Status::OBJECT_NAME_INVALID)
}

/// Where something is, from the top of the share: the names on the Mac.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Location(Vec<String>);

impl Location {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let path = text(bytes).ok_or(Status::OBJECT_NAME_INVALID)?;
        if path.starts_with('\\') {
            return Err(Status::INVALID_PARAMETER);
        }
        let path = path.strip_suffix('\\').unwrap_or(&path);
        if path.is_empty() {
            return Ok(Self::default());
        }
        let names: Vec<_> = path.split('\\').map(from_guest).collect::<Result<_>>()?;
        if names.len() > MAX_DEPTH {
            return Err(Status::NAME_TOO_LONG);
        }
        Ok(Self(names))
    }

    /// One of the Mac's, from the top of the share. There is none if it leads out of there, or if
    /// its names are not text.
    pub fn from_mac(path: &std::path::Path) -> Option<Self> {
        let names = path.components().map(|part| match part {
            std::path::Component::Normal(name) => name.to_str().map(str::to_owned),
            _ => None,
        });
        names.collect::<Option<_>>().map(Self)
    }

    /// The folder it is in, and its name there. The top of the share has none.
    pub fn split(&self) -> Option<(&[String], &str)> {
        let (name, folder) = self.0.split_last()?;
        Some((folder, name))
    }

    pub fn join(&self, name: &str) -> Self {
        let mut names = self.0.clone();
        names.push(name.into());
        Self(names)
    }

    /// Windows does not show files with this attribute. On the Mac, a dot has the same effect.
    pub fn is_hidden(&self) -> bool {
        self.split().is_some_and(|(_, name)| name.starts_with('.'))
    }

    /// The whole path as the guest writes it.
    pub fn to_guest(&self) -> String {
        if self.0.is_empty() {
            return "\\".into();
        }
        let names = self.0.iter().flat_map(|name| ["\\".into(), to_guest(name)]);
        names.collect()
    }
}

/// The same name with accents as characters of their own. Not all file systems find a file by both
/// spellings.
pub fn decomposed(name: &str) -> String {
    name.nfd().collect()
}

/// Where a symbolic link leads, split into names. The first one is empty if it starts at the root.
pub fn link_target(target: Vec<u8>) -> Vec<OsString> {
    use std::os::unix::ffi::OsStringExt;
    let is_name = |(at, name): &(usize, &[u8])| *at == 0 || !name.is_empty();
    let names = target.split(|byte| *byte == b'/').enumerate();
    names
        .filter(is_name)
        .map(|(_, name)| OsString::from_vec(name.to_vec()))
        .collect()
}

/// A pattern for names, in which some characters stand for others.
pub struct Pattern {
    parts: Vec<char>,
    /// The name on the Mac, if only one fits.
    literal: Option<String>,
}

/// Windows does not care about case. Letters that become several are left alone.
fn fold(character: char) -> char {
    let mut upper = character.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(upper), None) => upper,
        _ => character,
    }
}

impl Pattern {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        const LONGEST: usize = 512;
        if bytes.len() > LONGEST {
            return Err(Status::OBJECT_NAME_INVALID);
        }
        let pattern = text(bytes).ok_or(Status::OBJECT_NAME_INVALID)?;
        let pattern = if pattern.is_empty() { "*" } else { &pattern };
        Ok(Self {
            parts: pattern.nfc().map(fold).collect(),
            literal: from_guest(pattern).ok(),
        })
    }

    pub fn literal(&self) -> Option<&str> {
        self.literal.as_deref()
    }

    /// Whether `name` fits (MS-FSA, 2.1.4.4). Follows all possibilities at once, so that no
    /// pattern can take long.
    pub fn matches(&self, name: &str) -> bool {
        let name: Vec<char> = name.nfc().map(fold).collect();
        let last_dot = name.iter().rposition(|character| *character == '.');
        // Which parts of the pattern could be next.
        let mut open = vec![false; self.parts.len() + 1];
        open[0] = true;
        for (at, character) in name.iter().enumerate() {
            self.skip(&mut open, Some(*character));
            let mut next = vec![false; open.len()];
            for (part, expected) in self
                .parts
                .iter()
                .enumerate()
                .filter(|(part, _)| open[*part])
            {
                match expected {
                    '*' => next[part] = true,
                    // Everything up to the last dot.
                    '<' => next[part] |= Some(at) != last_dot,
                    '?' => next[part + 1] = true,
                    '>' => next[part + 1] |= *character != '.',
                    '"' => next[part + 1] |= *character == '.',
                    _ => next[part + 1] |= expected == character,
                }
            }
            open = next;
        }
        self.skip(&mut open, None);
        open[self.parts.len()]
    }

    /// Opens what comes after parts that can stand for nothing, if `next` is the next character.
    fn skip(&self, open: &mut [bool], next: Option<char>) {
        for (part, expected) in self.parts.iter().enumerate() {
            let can_skip = match expected {
                '*' | '<' => true,
                '>' => matches!(next, None | Some('.')),
                '"' => next.is_none(),
                _ => false,
            };
            if open[part] && can_skip {
                open[part + 1] = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::utf16;

    fn parse(path: &str) -> Result<Location> {
        Location::parse(&utf16(path))
    }

    #[test]
    fn paths_of_the_mac_have_names_for_the_guest() {
        let guest = |path: &str| crate::guest_path(std::path::Path::new(path));
        assert_eq!(
            guest("Users/me/a:b.txt").unwrap(),
            "\\Users\\me\\a\u{f022}b.txt"
        );
        assert_eq!(guest("Users/u\u{308}ber").unwrap(), "\\Users\\\u{fc}ber");
        assert_eq!(guest("").unwrap(), "\\");
        assert_eq!(guest("../etc"), None);
        assert_eq!(guest("/etc"), None);
    }

    #[test]
    fn names_survive_the_way_to_the_guest_and_back() {
        for (mac, guest) in [
            ("plain.txt", "plain.txt"),
            ("a:b", "a\u{f022}b"),
            (
                "\"*:<>?\\|",
                "\u{f020}\u{f021}\u{f022}\u{f023}\u{f024}\u{f025}\u{f026}\u{f027}",
            ),
            ("line\nbreak\x01\x1f", "line\u{f00a}break\u{f001}\u{f01f}"),
            ("dot.", "dot\u{f029}"),
            ("dots...", "dots..\u{f029}"),
            ("space ", "space\u{f028}"),
            (" a . b", " a . b"),
            (".hidden", ".hidden"),
            ("日本語 😀", "日本語 😀"),
            ("é", "é"),
        ] {
            assert_eq!(to_guest(mac), guest);
            assert_eq!(from_guest(guest).unwrap(), mac);
        }
        assert_eq!(to_guest("e\u{301}"), "\u{e9}");
        assert_eq!(decomposed("\u{e9}"), "e\u{301}");
    }

    #[test]
    fn paths_are_split_and_checked() {
        assert_eq!(parse("").unwrap(), Location::default());
        assert_eq!(parse("a\\b c\\d").unwrap().to_guest(), "\\a\\b c\\d");
        assert_eq!(parse("a\\").unwrap(), parse("a").unwrap());
        assert_eq!(parse("\\a").unwrap_err(), Status::INVALID_PARAMETER);
        for path in [
            "..",
            "a\\..",
            "..\\a",
            "a\\..\\b",
            ".",
            "a\\\\b",
            "a/b",
            "/etc",
            "../a",
            "a\0b",
            "a:b",
            "a::$DATA",
            "a*",
            "a?",
            "a|b",
            "a\nb",
            "\u{f029}",
            ".\u{f029}",
            "\u{f029}\u{f029}\\a",
        ] {
            let error = parse(path).unwrap_err();
            assert_eq!(error, Status::OBJECT_NAME_INVALID, "{path:?}");
        }
        assert!(Location::parse(b"a").is_err());
        assert!(Location::parse(&[0x00, 0xd8]).is_err());
        let deep = "a\\".repeat(MAX_DEPTH + 1);
        assert_eq!(parse(&deep).unwrap_err(), Status::NAME_TOO_LONG);
    }

    #[test]
    fn link_targets_are_split() {
        let split = |target: &str| link_target(target.into()).join(std::ffi::OsStr::new("|"));
        assert_eq!(split("a//b/../c/"), "a|b|..|c");
        assert_eq!(split("/a/b"), "|a|b");
        assert_eq!(split("/"), "");
    }

    #[test]
    fn patterns_match_as_in_windows() {
        let matches =
            |pattern: &str, name: &str| Pattern::parse(&utf16(pattern)).unwrap().matches(name);
        for (pattern, name) in [
            ("*", "anything.txt"),
            ("", "anything"),
            ("*.txt", "a.b.TXT"),
            ("A?C", "abc"),
            ("a*b*c", "aXXbYYbZc"),
            ("é*", "e\u{301}t\u{e9}"),
            ("<.txt", "a.b.txt"),
            ("<\"*", "file"),
            ("<\"*", "file.ext"),
            ("file\"", "file"),
            ("file\"", "file."),
            (">>>>.txt", "ab.txt"),
            (">>>", "ab"),
            ("ab>>>", "ab"),
        ] {
            assert!(matches(pattern, name), "{pattern} {name}");
        }
        for (pattern, name) in [
            ("*.txt", "a.txt2"),
            ("a?c", "ac"),
            ("a", "ab"),
            ("ab", "a"),
            ("*.*", "file"),
            ("file\"", "file.x"),
            (">>", "abc"),
            ("<b", "a.b.cb"),
            ("a<", "a.b.c"),
        ] {
            assert!(!matches(pattern, name), "{pattern} {name}");
        }
        // Would take forever if possibilities were tried one after another.
        assert!(!matches(&"*a".repeat(120), &"a".repeat(119)));
        assert!(Pattern::parse(&[b'a'; 514]).is_err());

        let literal = |pattern: &str| Pattern::parse(&utf16(pattern)).unwrap().literal;
        assert_eq!(literal("a\u{f022}b"), Some("a:b".into()));
        for pattern in ["", "*", "a?", "a<", "a>", "a\"", ".", ".."] {
            assert_eq!(literal(pattern), None);
        }
    }
}
