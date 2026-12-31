//! findex Query Syntax: a superset of the Everything app's search syntax. Parses a Query into a
//! tree of [`Node`]s that the Search Engine evaluates per Entry.
//!
//! Operators: space = AND, `|` = OR (binds tighter than AND, as in Everything), `!` = NOT,
//! `< >` = grouping, `" "` = literal text. Character entities (`&sp:`, `&vert:`, `&#65:` …) are
//! decoded while lexing. A Filter is `name:value`; modifiers (`case:`, `path:`, `regex:` …) stack
//! in front of a term or a Filter, and `filter:<a | b>` applies the Filter to every term inside.

use crate::values::{self, Cmp};

/// Why a Query couldn't be run. The message is shown to the user as is.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct QueryError(pub String);

fn err<T>(msg: impl Into<String>) -> Result<T, QueryError> {
    Err(QueryError(msg.into()))
}

/// Match options of one term.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "one flag per Everything modifier"
)]
pub(crate) struct Mods {
    pub case: bool,
    pub path: bool,
    pub file: bool,
    pub folder: bool,
    pub regex: bool,
    pub whole: bool,
    pub ww: bool,
    pub prefix: bool,
    pub suffix: bool,
    pub startwith: bool,
    pub endwith: bool,
    pub nowildcards: bool,
}

impl Mods {
    /// Applies a modifier name (`case`, `nocase`, …); false if `name` isn't one.
    fn set(&mut self, name: &str) -> bool {
        self.flag(name, true)
            || name
                .strip_prefix("no")
                .is_some_and(|base| self.flag(base, false))
    }

    fn flag(&mut self, base: &str, on: bool) -> bool {
        let flag = match base {
            "case" => &mut self.case,
            "path" => &mut self.path,
            "file" | "files" => &mut self.file,
            "folder" | "folders" => &mut self.folder,
            "regex" => &mut self.regex,
            "whole" | "wfn" | "wholefilename" => &mut self.whole,
            "ww" | "wholeword" | "wholewords" => &mut self.ww,
            "prefix" => &mut self.prefix,
            "suffix" => &mut self.suffix,
            "startwith" => &mut self.startwith,
            "endwith" => &mut self.endwith,
            "wildcards" => {
                self.nowildcards = !on;
                return true;
            }
            // Accepted for compatibility; findex already matches this way.
            "diacritics" | "highlight" | "ignorepunc" | "ignorews" | "ascii" | "utf8" => {
                return true;
            }
            _ => return false,
        };
        *flag = on;
        true
    }
}

/// What a text pattern is matched against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Target {
    Name,
    Stem,
    /// Full path of the Entry including its Name.
    FullPath,
    /// Full path of the parent folder.
    Parent,
}

/// A compiled text pattern.
#[derive(Debug, Clone)]
pub(crate) enum Pattern {
    /// Substring; lowercased unless the term is case-sensitive.
    Sub(String),
    /// Exact match; lowercased unless case-sensitive.
    Exact(String),
    Re(regex::Regex),
}

/// One test on an Entry.
#[derive(Debug, Clone)]
pub(crate) enum Test {
    /// Matches everything (`file:` alone still narrows through [`Mods`]).
    Any,
    Text(Target, Pattern),
    /// Extension in the list (lowercase, without dot).
    Ext(Vec<String>),
    /// Name in the list (lowercase).
    FileList(Vec<String>),
    Size(Cmp),
    DateModified(Cmp),
    Depth(Cmp),
    Len(Cmp),
    Root,
    Device(Pattern),
    /// A Folder with a child whose Name matches (`child:`).
    Child(Pattern),
    ChildCount(Cmp),
    ChildFiles(Cmp),
    ChildFolders(Cmp),
    /// A Folder without children (`empty:`).
    Empty,
    /// Another Entry has the same Name (`dupe:`).
    Dupe,
    /// A name-only test computed once per distinct Name before the search (`memo` module):
    /// index into the memo, and whether it holds for Files only (`ext:`).
    Memo(usize, bool),
    /// A test on the path, prepared before the search (`paths` module): index into the memo.
    Path(usize),
}

#[derive(Debug, Clone)]
pub(crate) struct Term {
    pub mods: Mods,
    pub test: Test,
}

#[derive(Debug, Clone)]
pub(crate) enum Node {
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Term(Term),
}

/// A parsed Query.
#[derive(Debug, Clone)]
pub(crate) struct Parsed {
    pub root: Node,
    /// `count:` limit on the Results.
    pub limit: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Word(String),
    Or,
    Not,
    Open,
    Close,
}

/// Filters whose value may be a `<a | b>` group (text-like values).
const GROUPABLE: &[&str] = &[
    "ext", "name", "stem", "parent", "location", "infolder", "device", "filelist",
];

/// Filters the Everything app has that findex can't answer yet (their data isn't indexed).
const UNSUPPORTED: &[&str] = &[
    "album",
    "artist",
    "attrib",
    "attributes",
    "bitdepth",
    "comment",
    "content",
    "dc",
    "datecreated",
    "da",
    "dateaccessed",
    "dr",
    "daterun",
    "genre",
    "height",
    "length",
    "rating",
    "run-count",
    "runcount",
    "si",
    "tag",
    "title",
    "track",
    "type",
    "width",
    "binary",
    "hex",
    "fromdisk",
];

/// Extensions behind the macros (same lists as the Everything app's default Filters).
pub(crate) const MACROS: &[(&str, &str)] = &[
    (
        "audio",
        "aac;ac3;aif;aifc;aiff;amr;ape;au;cda;dts;fla;flac;it;m1a;m2a;m3u;m4a;m4b;m4p;mid;midi;mka;mod;mp2;mp3;mpa;ogg;opus;ra;rmi;snd;spc;umx;voc;wav;wma;xm",
    ),
    (
        "zip",
        "7z;ace;arj;bz2;cab;gz;gzip;jar;r00;r01;r02;r03;r04;r05;r06;r07;r08;r09;r10;r11;r12;r13;r14;r15;r16;r17;r18;r19;r20;r21;r22;r23;r24;r25;r26;r27;r28;r29;rar;tar;tgz;txz;xz;z;zip;zst",
    ),
    (
        "doc",
        "c;chm;cpp;csv;cxx;doc;docm;docx;dot;dotm;dotx;h;hpp;htm;html;hxx;ini;java;js;json;lua;md;mht;mhtml;odp;ods;odt;pdf;potx;potm;ppam;ppsm;ppsx;pps;ppt;pptm;pptx;rs;rtf;sldm;sldx;thmx;toml;ts;txt;vsd;wpd;wps;wri;xlam;xls;xlsb;xlsm;xlsx;xltm;xltx;xml;yaml;yml",
    ),
    ("exe", "apk;appimage;bat;cmd;com;exe;msi;msix;ps1;scr;sh"),
    (
        "image",
        "ani;avif;bmp;gif;heic;heif;ico;jfif;jpe;jpeg;jpg;jxl;pcx;png;psd;raw;svg;tga;tif;tiff;webp;wmf",
    ),
    (
        "video",
        "3g2;3gp;3gp2;3gpp;amv;asf;avi;bik;divx;dvr-ms;flv;m1v;m2t;m2ts;m2v;m4v;mkv;mov;mp4;mpeg;mpg;mts;ogm;ogv;qt;rm;rmvb;ts;vob;webm;wm;wmv",
    ),
];

fn macro_exts(name: &str) -> Option<Vec<String>> {
    let name = match name {
        "pic" | "picture" | "pictures" | "images" => "image",
        "compressed" | "archive" => "zip",
        "document" | "docs" => "doc",
        "executable" => "exe",
        "videos" => "video",
        other => other,
    };
    MACROS
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, list)| list.split(';').map(str::to_owned).collect())
}

/// `&sp:`, `&#65:`, `&#x41:` … at `s`; returns the character and the bytes consumed.
fn entity(s: &str) -> Option<(char, usize)> {
    let end = s.find(':')?;
    let body = s.get(1..end)?;
    let c = match body {
        "sp" => ' ',
        "vert" => '|',
        "excl" => '!',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "amp" => '&',
        _ => {
            let num = body.strip_prefix('#')?;
            let code = match num.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => num.parse().ok()?,
            };
            char::from_u32(code)?
        }
    };
    Some((c, end + 1))
}

/// Splits a Query into tokens; see the module docs for the rules.
fn lex(text: &str) -> Vec<Tok> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    // Filter prefixes of open `filter:<…>` groups; words inside get them prepended.
    let mut prefixes: Vec<Option<String>> = Vec::new();
    let flush = |word: &mut String, out: &mut Vec<Tok>, prefixes: &[Option<String>]| {
        if !word.is_empty() {
            let prefix: String = prefixes.iter().flatten().map(String::as_str).collect();
            out.push(Tok::Word(prefix + word));
            word.clear();
        }
    };
    let mut i = 0;
    while let Some(c) = text[i..].chars().next() {
        let len = c.len_utf8();
        if c == '"' {
            quoted = !quoted;
        } else if c == '&'
            && let Some((lit, used)) = entity(&text[i..])
        {
            word.push(lit);
            i += used;
            continue;
        } else if quoted {
            word.push(c);
        } else if c.is_whitespace() {
            flush(&mut word, &mut out, &prefixes);
        } else if c == '|' {
            flush(&mut word, &mut out, &prefixes);
            out.push(Tok::Or);
        } else if c == '!' && word.is_empty() {
            out.push(Tok::Not);
        } else if c == '<' && word.is_empty() {
            out.push(Tok::Open);
            prefixes.push(None);
        } else if c == '<' && word.ends_with(':') && groupable_prefix(&word) {
            // `ext:<jpg | png>`: the group's words become `ext:jpg`, `ext:png`.
            prefixes.push(Some(std::mem::take(&mut word)));
            out.push(Tok::Open);
        } else if c == '>' && !prefixes.is_empty() && !word.ends_with(':') {
            flush(&mut word, &mut out, &prefixes);
            prefixes.pop();
            out.push(Tok::Close);
        } else {
            word.push(c);
        }
        i += len;
    }
    flush(&mut word, &mut out, &prefixes);
    out
}

/// True when `word` (ending in `:`) names a groupable Filter, possibly after modifiers.
fn groupable_prefix(word: &str) -> bool {
    let name = word.trim_end_matches(':').rsplit(':').next().unwrap_or("");
    GROUPABLE.contains(&name.to_lowercase().as_str())
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    global: Mods,
    limit: Option<usize>,
    now_ns: i64,
}

/// Parses `text`; `now_ns` anchors relative dates (`today`, `lastweek`).
///
/// # Errors
/// Unsupported Filters and malformed values.
pub(crate) fn parse(text: &str, now_ns: i64) -> Result<Parsed, QueryError> {
    let mut p = Parser {
        toks: lex(text),
        pos: 0,
        global: Mods::default(),
        limit: None,
        now_ns,
    };
    let root = p.and()?;
    if p.pos < p.toks.len() {
        return err("unbalanced `>` in the Query");
    }
    Ok(Parsed {
        root,
        limit: p.limit,
    })
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    /// AND of OR-groups, up to a `>` or the end.
    fn and(&mut self) -> Result<Node, QueryError> {
        let mut parts = Vec::new();
        while let Some(t) = self.peek() {
            if *t == Tok::Close {
                break;
            }
            if *t == Tok::Or {
                self.pos += 1; // a stray `|` (leading or doubled) is ignored
                continue;
            }
            parts.push(self.or()?);
        }
        Ok(match parts.len() {
            1 => parts.remove(0),
            _ => Node::And(parts),
        })
    }

    fn or(&mut self) -> Result<Node, QueryError> {
        let mut parts = vec![self.unary()?];
        while self.peek() == Some(&Tok::Or) {
            self.pos += 1;
            match self.peek() {
                None | Some(Tok::Close | Tok::Or) => break,
                _ => parts.push(self.unary()?),
            }
        }
        Ok(match parts.len() {
            1 => parts.remove(0),
            _ => Node::Or(parts),
        })
    }

    fn unary(&mut self) -> Result<Node, QueryError> {
        match self.toks.get(self.pos).cloned() {
            Some(Tok::Not) => {
                self.pos += 1;
                if self.peek().is_none() {
                    return Ok(any());
                }
                Ok(Node::Not(Box::new(self.unary()?)))
            }
            Some(Tok::Open) => {
                self.pos += 1;
                let inner = self.and()?;
                if self.peek() == Some(&Tok::Close) {
                    self.pos += 1;
                }
                Ok(inner)
            }
            Some(Tok::Word(w)) => {
                self.pos += 1;
                self.word(&w)
            }
            Some(Tok::Close | Tok::Or) | None => Ok(any()),
        }
    }

    /// One word: modifiers, then a Filter, a macro, or text.
    fn word(&mut self, word: &str) -> Result<Node, QueryError> {
        let mut mods = self.global;
        let mut rest = word;
        while let Some(colon) = rest.find(':').filter(|&c| c > 0) {
            let raw = &rest[..colon];
            let value = &rest[colon + 1..];
            let (global, name) = match raw.strip_prefix('?') {
                Some(n) => (true, n.to_lowercase()),
                None => (false, raw.to_lowercase()),
            };
            if global {
                if !self.global.set(&name) {
                    return err(format!("unknown modifier `?{name}:`"));
                }
                mods = self.global;
                rest = value;
                if rest.is_empty() {
                    return Ok(any());
                }
                continue;
            }
            if mods.set(&name) {
                rest = value;
                continue;
            }
            return self.filter(&name, value, mods);
        }
        Self::text(rest, mods, None)
    }

    fn filter(&mut self, name: &str, value: &str, mods: Mods) -> Result<Node, QueryError> {
        let term = |test| Ok(Node::Term(Term { mods, test }));
        match name {
            "ext" => term(Test::Ext(list(value))),
            "filelist" => term(Test::FileList(list(value))),
            "size" => term(Test::Size(values::size(value)?)),
            "dm" | "datemodified" => term(Test::DateModified(values::date(value, self.now_ns)?)),
            "depth" | "parents" => term(Test::Depth(values::number(value)?)),
            "len" => term(Test::Len(values::number(value)?)),
            "root" => term(Test::Root),
            "child" => term(Test::Child(compile(value, mods, true)?)),
            "childcount" | "child-count" => term(Test::ChildCount(values::number(value)?)),
            "childfilecount" | "child-file-count" => term(Test::ChildFiles(values::number(value)?)),
            "childfoldercount" | "child-folder-count" => {
                term(Test::ChildFolders(values::number(value)?))
            }
            "empty" => term(Test::Empty),
            "dupe" => term(Test::Dupe),
            "count" => {
                let n: usize = value
                    .parse()
                    .map_err(|_| QueryError(format!("`count:` needs a number, not `{value}`")))?;
                self.limit = Some(self.limit.map_or(n, |l| l.min(n)));
                Ok(any())
            }
            "device" => term(Test::Device(compile(value, mods, false)?)),
            "name" => Self::text(value, mods, Some(Target::Name)),
            "stem" => Self::text(value, mods, Some(Target::Stem)),
            "parent" | "infolder" => {
                let trimmed = value.trim_end_matches(['\\', '/']);
                let exact = if mods.case {
                    trimmed.to_owned()
                } else {
                    trimmed.to_lowercase()
                };
                term(Test::Text(Target::Parent, Pattern::Exact(exact)))
            }
            "location" => Self::text(value, mods, Some(Target::Parent)),
            n if UNSUPPORTED.contains(&n) => err(format!(
                "`{n}:` isn't supported yet: findex doesn't index that data"
            )),
            n => match macro_exts(n) {
                Some(exts) => {
                    let macro_term = Node::Term(Term {
                        mods,
                        test: Test::Ext(exts),
                    });
                    if value.is_empty() {
                        Ok(macro_term)
                    } else {
                        Ok(Node::And(vec![macro_term, Self::text(value, mods, None)?]))
                    }
                }
                // Not a Filter (a drive such as `c:`, or a URL): plain text.
                None => Self::text(&format!("{n}:{value}"), mods, None),
            },
        }
    }

    /// A text term. Text with a path separator or a drive (`c:`) matches the full path.
    fn text(text: &str, mods: Mods, target: Option<Target>) -> Result<Node, QueryError> {
        if text.is_empty() && target.is_none() {
            return Ok(Node::Term(Term {
                mods,
                test: Test::Any,
            }));
        }
        let target = target.unwrap_or(
            if mods.path || (!mods.regex && (text.contains(['\\', '/']) || is_drive(text))) {
                Target::FullPath
            } else {
                Target::Name
            },
        );
        let pattern = compile(text, mods, true)?;
        Ok(Node::Term(Term {
            mods,
            test: Test::Text(target, pattern),
        }))
    }
}

fn any() -> Node {
    Node::Term(Term {
        mods: Mods::default(),
        test: Test::Any,
    })
}

fn is_drive(text: &str) -> bool {
    let b = text.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// `a;b;.c` as lowercase items without leading dots.
fn list(value: &str) -> Vec<String> {
    value
        .split(';')
        .map(|s| s.trim().trim_start_matches('.').to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Builds the matcher for `text` under `mods`. `wildcards` enables `*` and `?`.
fn compile(text: &str, mods: Mods, wildcards: bool) -> Result<Pattern, QueryError> {
    let ci = if mods.case { "" } else { "(?i)" };
    let re = |body: String| {
        regex::Regex::new(&format!("{ci}{body}"))
            .map(Pattern::Re)
            .map_err(|e| QueryError(format!("invalid pattern `{text}`: {e}")))
    };
    if mods.regex {
        return re(text.to_owned());
    }
    if wildcards && !mods.nowildcards && text.contains(['*', '?']) {
        return re(format!("^{}$", glob(text)));
    }
    let lit = regex::escape(text);
    if mods.whole {
        re(format!("^{lit}$"))
    } else if mods.ww {
        re(format!(r"(?:^|\W){lit}(?:$|\W)"))
    } else if mods.startwith {
        re(format!("^{lit}"))
    } else if mods.endwith {
        re(format!("{lit}$"))
    } else if mods.prefix {
        re(format!(r"(?:^|\W){lit}"))
    } else if mods.suffix {
        re(format!(r"{lit}(?:$|\W)"))
    } else if mods.case {
        Ok(Pattern::Sub(text.to_owned()))
    } else {
        Ok(Pattern::Sub(text.to_lowercase()))
    }
}

/// Glob to regex: `*` = anything but a path separator, `**` = anything, `?` = one character.
fn glob(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                out.push_str(".*");
            }
            '*' => out.push_str(r"[^\\/]*"),
            '?' => out.push_str(r"[^\\/]"),
            c => out.push_str(&regex::escape(c.encode_utf8(&mut [0; 4]))),
        }
    }
    out
}

#[cfg(test)]
#[path = "query_tests.rs"]
mod tests;
