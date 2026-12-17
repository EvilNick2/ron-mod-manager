//! Reads and edits Valve's text KeyValues files (localconfig.vdf, appmanifest_*.acf).
//! An edit replaces or inserts only the bytes it changes, so the rest of the file stays as Steam wrote it.

const STEAM_ID64_BASE: u64 = 76561197960265728;

#[derive(Debug)]
struct Node {
    key: String,
    value: Value,
}

#[derive(Debug)]
enum Value {
    /// Byte range of the token, quotes included
    Str { span: (usize, usize), text: String },
    /// Byte offset of the closing brace
    Block { close: usize, children: Vec<Node> },
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

enum Tok {
    Str((usize, usize), String),
    Open,
    Close(usize),
}

impl<'a> Parser<'a> {
    fn skip_space(&mut self) {
        let bytes = self.src.as_bytes();
        loop {
            while self.pos < bytes.len() && bytes[self.pos].is_ascii_whitespace() {
                self.pos += 1;
            }
            if self.src[self.pos..].starts_with("//") {
                while self.pos < bytes.len() && bytes[self.pos] != b'\n' {
                    self.pos += 1;
                }
            } else {
                return;
            }
        }
    }

    fn next(&mut self) -> Result<Option<Tok>, String> {
        self.skip_space();
        let bytes = self.src.as_bytes();
        let Some(&c) = bytes.get(self.pos) else { return Ok(None) };
        let start = self.pos;
        match c {
            b'{' => {
                self.pos += 1;
                Ok(Some(Tok::Open))
            }
            b'}' => {
                self.pos += 1;
                Ok(Some(Tok::Close(start)))
            }
            b'"' => {
                self.pos += 1;
                while self.pos < bytes.len() && bytes[self.pos] != b'"' {
                    self.pos += if bytes[self.pos] == b'\\' { 2 } else { 1 };
                }
                if self.pos >= bytes.len() {
                    return Err(format!("Unterminated string at byte {}", start));
                }
                self.pos += 1;
                Ok(Some(Tok::Str((start, self.pos), unescape(&self.src[start + 1..self.pos - 1]))))
            }
            _ => {
                while self.pos < bytes.len() && !bytes[self.pos].is_ascii_whitespace() && !b"{}\"".contains(&bytes[self.pos]) {
                    self.pos += 1;
                }
                Ok(Some(Tok::Str((start, self.pos), self.src[start..self.pos].to_string())))
            }
        }
    }

    /// Reads key and value pairs until a closing brace, or the end at the top level
    fn block(&mut self, top: bool) -> Result<(Vec<Node>, usize), String> {
        let mut nodes = Vec::new();
        loop {
            let key = match self.next()? {
                None if top => return Ok((nodes, self.src.len())),
                None => return Err("Missing closing brace".to_string()),
                Some(Tok::Close(at)) if !top => return Ok((nodes, at)),
                Some(Tok::Str(_, key)) => key,
                Some(_) => return Err(format!("Unexpected brace at byte {}", self.pos - 1)),
            };
            let value = match self.next()? {
                Some(Tok::Str(span, text)) => Value::Str { span, text },
                Some(Tok::Open) => {
                    let (children, close) = self.block(false)?;
                    Value::Block { close, children }
                }
                _ => return Err(format!("Key {:?} has no value", key)),
            };
            nodes.push(Node { key, value });
        }
    }
}

fn parse(src: &str) -> Result<Vec<Node>, String> {
    Parser { src, pos: 0 }.block(true).map(|(nodes, _)| nodes)
}

fn unescape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            _ => out.push(c),
        }
    }
    out
}

/// How far `path` got: parent keys matched, the closing brace of the deepest block reached, and the leaf if found.
/// Steam files can repeat a block key, so every block with a matching key is searched.
struct Walk<'n> {
    depth: usize,
    close: Option<usize>,
    leaf: Option<&'n Node>,
}

// Keys compare without case, as Steam does
fn walk<'n>(nodes: &'n [Node], close: Option<usize>, path: &[&str], depth: usize) -> Walk<'n> {
    let mut best = Walk { depth, close, leaf: None };
    for node in nodes.iter().filter(|n| n.key.eq_ignore_ascii_case(path[0])) {
        if path.len() == 1 {
            return Walk { depth, close, leaf: Some(node) };
        }
        if let Value::Block { close: c, children } = &node.value {
            let found = walk(children, Some(*c), &path[1..], depth + 1);
            if found.leaf.is_some() {
                return found;
            }
            if found.depth > best.depth {
                best = found;
            }
        }
    }
    best
}

/// The string at `path`, or None when a key is missing or holds a block
pub fn get(src: &str, path: &[&str]) -> Result<Option<String>, String> {
    let nodes = parse(src)?;
    Ok(match walk(&nodes, None, path, 0).leaf.map(|n| &n.value) {
        Some(Value::Str { text, .. }) => Some(text.clone()),
        _ => None,
    })
}

/// The keys inside the block at `path`, with their value when it is a string
pub fn entries(src: &str, path: &[&str]) -> Result<Vec<(String, Option<String>)>, String> {
    let nodes = parse(src)?;
    let children = match path.is_empty() {
        true => &nodes[..],
        false => match walk(&nodes, None, path, 0).leaf.map(|n| &n.value) {
            Some(Value::Block { children, .. }) => &children[..],
            _ => return Ok(Vec::new()),
        },
    };
    Ok(children
        .iter()
        .map(|n| {
            let text = match &n.value {
                Value::Str { text, .. } => Some(text.clone()),
                Value::Block { .. } => None,
            };
            (n.key.clone(), text)
        })
        .collect())
}

/// Sets the string at `path`, creating missing blocks, and returns the new file text
pub fn set(src: &str, path: &[&str], value: &str) -> Result<String, String> {
    if path.is_empty() {
        return Err("Empty path".to_string());
    }
    let nodes = parse(src)?;
    let newline = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let found = walk(&nodes, None, path, 0);
    match found.leaf.map(|n| &n.value) {
        Some(Value::Str { span, .. }) => Ok(format!("{}\"{}\"{}", &src[..span.0], escape(value), &src[span.1..])),
        Some(Value::Block { .. }) => Err(format!("{:?} is a block, not a value", path[path.len() - 1])),
        None => Ok(insert(src, found.close, found.depth, &path[found.depth..], value, newline)),
    }
}

/// Inserts `rest` as nested blocks ending in the value, just before `close` (the end of the file when None)
fn insert(src: &str, close: Option<usize>, depth: usize, rest: &[&str], value: &str, nl: &str) -> String {
    let mut text = String::new();
    for (i, key) in rest.iter().enumerate() {
        let tabs = "\t".repeat(depth + i);
        if i + 1 == rest.len() {
            text.push_str(&format!("{}\"{}\"\t\t\"{}\"{}", tabs, escape(key), escape(value), nl));
        } else {
            text.push_str(&format!("{}\"{}\"{}{}{{{}", tabs, escape(key), nl, tabs, nl));
        }
    }
    for i in (0..rest.len() - 1).rev() {
        text.push_str(&format!("{}}}{}", "\t".repeat(depth + i), nl));
    }
    // Before the closing brace's line, so its own indent stays with it
    let at = match close {
        Some(c) => {
            let line = src[..c].rfind('\n').map(|i| i + 1).unwrap_or(0);
            if src[line..c].trim().is_empty() { line } else { c }
        }
        None => src.len(),
    };
    let lead = if at > 0 && !src[..at].ends_with('\n') { nl } else { "" };
    format!("{}{}{}{}", &src[..at], lead, text, &src[at..])
}

/// The `userdata` folder number of the account that owns an installed app, from its appmanifest's LastOwner
pub fn owner_account(manifest: &str) -> Option<u32> {
    account_of(&get(manifest, &["AppState", "LastOwner"]).ok()??)
}

/// The `userdata` folder number for a SteamID64
pub fn account_of(id64: &str) -> Option<u32> {
    let account = id64.trim().parse::<u64>().ok()?.checked_sub(STEAM_ID64_BASE)?;
    u32::try_from(account).ok().filter(|a| *a != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCALCONFIG: &str = "\"UserLocalConfigStore\"\n{\n\t\"Software\"\n\t{\n\t\t\"Valve\"\n\t\t{\n\t\t\t\"Steam\"\n\t\t\t{\n\t\t\t\t\"apps\"\n\t\t\t\t{\n\t\t\t\t\t\"1144200\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"LastPlayed\"\t\t\"1765900000\"\n\t\t\t\t\t\t\"LaunchOptions\"\t\t\"PROTON_ENABLE_WAYLAND=1 %command% -dx12\"\n\t\t\t\t\t}\n\t\t\t\t\t\"730\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"LastPlayed\"\t\t\"1\"\n\t\t\t\t\t}\n\t\t\t\t}\n\t\t\t}\n\t\t}\n\t}\n\t\"friends\"\n\t{\n\t\t\"PersonaName\"\t\t\"x\"\n\t}\n}\n";
    const PATH: [&str; 6] = ["UserLocalConfigStore", "Software", "Valve", "Steam", "apps", "1144200"];

    fn options_path() -> Vec<&'static str> {
        PATH.iter().copied().chain(["LaunchOptions"]).collect()
    }

    #[test]
    fn reads_a_nested_value() {
        assert_eq!(get(LOCALCONFIG, &options_path()).unwrap().as_deref(), Some("PROTON_ENABLE_WAYLAND=1 %command% -dx12"));
        assert_eq!(get(LOCALCONFIG, &["UserLocalConfigStore", "friends", "PersonaName"]).unwrap().as_deref(), Some("x"));
    }

    #[test]
    fn keys_match_without_case() {
        let path = ["userlocalconfigstore", "software", "valve", "steam", "Apps", "1144200", "launchoptions"];
        assert!(get(LOCALCONFIG, &path).unwrap().is_some());
    }

    #[test]
    fn missing_key_or_block_reads_as_none() {
        assert_eq!(get(LOCALCONFIG, &["UserLocalConfigStore", "Software", "Valve", "Steam", "apps", "730", "LaunchOptions"]).unwrap(), None);
        assert_eq!(get(LOCALCONFIG, &["UserLocalConfigStore", "Software"]).unwrap(), None);
    }

    #[test]
    fn replacing_a_value_changes_only_its_bytes() {
        let out = set(LOCALCONFIG, &options_path(), "new").unwrap();
        assert_eq!(out, LOCALCONFIG.replace("PROTON_ENABLE_WAYLAND=1 %command% -dx12", "new"));
    }

    #[test]
    fn values_with_quotes_and_backslashes_round_trip() {
        let value = r#""C:\Program Files\RoN Mod Manager\ron-mod-manager.exe" --launch %command%"#;
        let out = set(LOCALCONFIG, &options_path(), value).unwrap();
        assert!(out.contains(r#""\"C:\\Program Files\\RoN Mod Manager\\ron-mod-manager.exe\" --launch %command%""#));
        assert_eq!(get(&out, &options_path()).unwrap().as_deref(), Some(value));
    }

    #[test]
    fn adds_a_missing_key_inside_its_block() {
        let path = ["UserLocalConfigStore", "Software", "Valve", "Steam", "apps", "730", "LaunchOptions"];
        let out = set(LOCALCONFIG, &path, "-novid").unwrap();
        assert!(out.contains("\t\t\t\t\t\t\"LastPlayed\"\t\t\"1\"\n\t\t\t\t\t\t\"LaunchOptions\"\t\t\"-novid\"\n\t\t\t\t\t}\n"));
        assert_eq!(get(&out, &path).unwrap().as_deref(), Some("-novid"));
        assert_eq!(get(&out, &options_path()).unwrap().as_deref(), Some("PROTON_ENABLE_WAYLAND=1 %command% -dx12"));
    }

    #[test]
    fn adds_a_missing_app_block() {
        let path = ["UserLocalConfigStore", "Software", "Valve", "Steam", "apps", "999", "LaunchOptions"];
        let out = set(LOCALCONFIG, &path, "x").unwrap();
        assert!(out.contains("\t\t\t\t\t\"999\"\n\t\t\t\t\t{\n\t\t\t\t\t\t\"LaunchOptions\"\t\t\"x\"\n\t\t\t\t\t}\n\t\t\t\t}\n"));
        assert_eq!(get(&out, &path).unwrap().as_deref(), Some("x"));
        assert!(parse(&out).is_ok());
    }

    #[test]
    fn keeps_windows_line_endings() {
        let crlf = LOCALCONFIG.replace('\n', "\r\n");
        let path = ["UserLocalConfigStore", "Software", "Valve", "Steam", "apps", "730", "LaunchOptions"];
        let out = set(&crlf, &path, "x").unwrap();
        assert!(!out.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn searches_every_block_with_a_repeated_key() {
        let src = "\"S\" { \"apps\" { \"480\" { \"A\" \"1\" } } \"apps\" { \"1144200\" { \"LaunchOptions\" \"-dx12\" } } }\n";
        assert_eq!(get(src, &["S", "apps", "1144200", "LaunchOptions"]).unwrap().as_deref(), Some("-dx12"));
        let out = set(src, &["S", "apps", "1144200", "LaunchOptions"], "x").unwrap();
        assert_eq!(out, src.replace("-dx12", "x"));
    }

    #[test]
    fn refuses_a_block_where_a_value_goes() {
        assert!(set(LOCALCONFIG, &["UserLocalConfigStore", "Software"], "x").is_err());
    }

    #[test]
    fn broken_files_are_errors() {
        assert!(get("\"a\"\n{\n\t\"b\"\t\t\"c\"\n", &["a", "b"]).is_err());
        assert!(get("\"a\"\n{\n\t\"b\"\t\t\"c\n}\n", &["a", "b"]).is_err());
    }

    #[test]
    fn inserts_into_a_block_on_one_line() {
        let out = set("\"a\" { \"b\" \"c\" }\n", &["a", "d"], "e").unwrap();
        assert_eq!(get(&out, &["a", "b"]).unwrap().as_deref(), Some("c"));
        assert_eq!(get(&out, &["a", "d"]).unwrap().as_deref(), Some("e"));
    }

    #[test]
    fn skips_comments() {
        assert_eq!(get("// note\n\"a\" { \"b\" \"c\" } // end\n", &["a", "b"]).unwrap().as_deref(), Some("c"));
    }

    #[test]
    fn lists_a_blocks_entries() {
        let src = "\"libraryfolders\" { \"0\" { \"path\" \"/a\" } \"1\" { \"path\" \"/b\" } \"note\" \"x\" }";
        let keys: Vec<_> = entries(src, &["libraryfolders"]).unwrap();
        assert_eq!(keys, vec![("0".into(), None), ("1".into(), None), ("note".into(), Some("x".into()))]);
        assert!(entries(src, &["missing"]).unwrap().is_empty());
    }

    #[test]
    fn owner_account_is_the_userdata_folder() {
        let manifest = "\"AppState\"\n{\n\t\"appid\"\t\t\"1144200\"\n\t\"LastOwner\"\t\t\"76561198838662580\"\n}\n";
        assert_eq!(owner_account(manifest), Some(878396852));
        assert_eq!(owner_account("\"AppState\"\n{\n\t\"LastOwner\"\t\t\"0\"\n}\n"), None);
        assert_eq!(owner_account("\"AppState\"\n{\n}\n"), None);
    }
}
