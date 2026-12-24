//! Writes ASC MHL v2.0 generations (`ascmhl/NNNN_*.mhl` plus `ascmhl_chain.xml`) from hashes the
//! caller already computed; media files are never read, only the existing `ascmhl` folder.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use roxmltree::Node;
use sha2::{Digest, Sha512};

use crate::core::safe_path::{create_temporary, read_list, ALL_LISTS};

const FOLDER: &str = "ascmhl";
const CHAIN_FILE: &str = "ascmhl_chain.xml";
const MHL_NS: &str = "urn:ASC:MHL:v2.0";
const CHAIN_NS: &str = "urn:ASC:MHL:DIRECTORY:v2.0";
const TOOL_NAME: &str = "GuardianCopy";
/// The official default (`.DS_Store`, `ascmhl`, `ascmhl/`) plus the app's reports and AppleDouble files.
const IGNORE_PATTERNS: [&str; 6] = [
    ".DS_Store",
    "ascmhl",
    "ascmhl/",
    "GuardianCopy 报告",
    ".guardiancopy-reports",
    "._*",
];
/// All ignore patterns together. They come from the card, and each is compared with every file.
const LONGEST_PATTERNS: usize = 8192;
const C4_ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

pub struct Entry {
    pub relative: PathBuf,
    pub bytes: u64,
    pub modified: Option<SystemTime>,
    /// 32 lowercase hex digits, canonical big-endian.
    pub xxh128: String,
}

/// Adds one generation to root/ascmhl (creates it if needed) and returns the path of the new .mhl file.
pub fn write_generation(
    root: &Path,
    entries: &[Entry],
    tool_version: &str,
    now: SystemTime,
) -> io::Result<PathBuf> {
    if !tool_version.chars().all(is_xml_char) {
        return Err(invalid_input(format!("版本号含有 XML 不允许的字符：{tool_version:?}")));
    }
    let root_name = root_name(root)?;
    let mut records = entries.iter().map(record).collect::<io::Result<Vec<_>>>()?;
    let folder = root.join(FOLDER);
    if fs::symlink_metadata(&folder).is_ok_and(|m| !m.is_dir()) {
        return Err(invalid_data(format!("{FOLDER} 是链接或文件，不是文件夹")));
    }
    let history = load_history(&folder)?;
    let patterns = ignore_patterns(&history.ignore);
    if patterns.iter().map(|p| p.len() + 1).sum::<usize>() > LONGEST_PATTERNS {
        return Err(invalid_data("已有 MHL 里的忽略规则太多或太长".to_owned()));
    }
    records.retain(|r| !is_ignored(&r.path, &patterns));
    sort_and_check_unique(&mut records)?;

    let number = highest_number(&history.chain) + 1;
    let name = format!("{number:04}_{root_name}_{}.mhl", utc_stamp(now)?);
    let mhl = render_hashlist(&records, &history, &patterns, tool_version, now)?;

    match fs::create_dir(&folder) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    let mhl_path = folder.join(&name);
    if fs::symlink_metadata(&mhl_path).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("MHL 文件已存在，不会覆盖：{name}"),
        ));
    }
    write_atomically(&folder, &name, mhl.as_bytes())?;

    let mut chain = history.chain;
    chain.push(ChainEntry { c4: c4_id(mhl.as_bytes()), path: name, sequence: Some(number) });
    write_atomically(&folder, CHAIN_FILE, render_chain(&chain).as_bytes())?;
    Ok(mhl_path)
}

struct Record<'a> {
    path: String,
    entry: &'a Entry,
}

fn record(entry: &Entry) -> io::Result<Record<'_>> {
    let path = posix_path(&entry.relative)?;
    let hex = entry.xxh128.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    if entry.xxh128.len() != 32 || !hex {
        return Err(invalid_input(format!("xxh128 必须是 32 位小写十六进制：{path}")));
    }
    Ok(Record { path, entry })
}

fn posix_path(relative: &Path) -> io::Result<String> {
    let not_relative = || invalid_data(format!("路径必须是相对路径且不含 ..：{}", relative.display()));
    let mut parts = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str().ok_or_else(|| {
                invalid_data(format!("路径不是有效的 UTF-8：{}", relative.display()))
            })?),
            Component::CurDir => {}
            _ => return Err(not_relative()),
        }
    }
    let path = parts.join("/");
    if path.is_empty() {
        return Err(not_relative());
    }
    if !path.chars().all(is_xml_char) {
        return Err(invalid_data(format!("路径含有 XML 1.0 不允许的字符：{path:?}")));
    }
    Ok(path)
}

fn is_xml_char(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\r' | '\u{20}'..='\u{D7FF}' | '\u{E000}'..='\u{FFFD}' | '\u{10000}'..)
}

fn root_name(root: &Path) -> io::Result<String> {
    let name = match root.file_name() {
        Some(name) => name.to_owned(),
        None => fs::canonicalize(root)?
            .file_name()
            .map(ToOwned::to_owned)
            .ok_or_else(|| invalid_data("无法确定根目录名称".to_owned()))?,
    };
    let name = name
        .into_string()
        .map_err(|n| invalid_data(format!("根目录名不是有效的 UTF-8：{}", n.to_string_lossy())))?;
    if !name.chars().all(is_xml_char) {
        return Err(invalid_data(format!("根目录名含有 XML 1.0 不允许的字符：{name:?}")));
    }
    Ok(name)
}

fn sort_and_check_unique(records: &mut [Record]) -> io::Result<()> {
    records.sort_by(|a, b| a.path.split('/').cmp(b.path.split('/')));
    match records.windows(2).find(|pair| pair[0].path == pair[1].path) {
        Some(pair) => Err(invalid_input(format!("路径重复：{}", pair[0].path))),
        None => Ok(()),
    }
}

// ---------- existing history ----------

struct ChainEntry {
    path: String,
    c4: String,
    sequence: Option<u64>,
}

#[derive(Default)]
struct History {
    chain: Vec<ChainEntry>,
    /// Latest earlier xxh128 per file path; `None` if the path only has other hash formats.
    hashes: HashMap<String, Option<String>>,
    /// Ignore patterns of the latest generation.
    ignore: Vec<String>,
}

impl History {
    fn action(&self, path: &str, xxh128: &str) -> &'static str {
        match self.hashes.get(path) {
            // An earlier generation holds only other formats (e.g. md5) for this path. The reference
            // tool marks a new format "verified" only after re-verifying an old format in the same
            // run; this module never reads media files, so it cannot do that. The first hash of a
            // format is therefore recorded as "original", which the spec defines as a first hash.
            None | Some(None) => "original",
            Some(Some(earlier)) if earlier == xxh128 => "verified",
            Some(Some(_)) => "failed",
        }
    }

    fn add_generation(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let broken = || invalid_data(format!("MHL 文件 XML 损坏：{name}"));
        let text = std::str::from_utf8(bytes).map_err(|_| broken())?;
        let doc = Some(text).filter(|t| !is_nested_deeply(t)).and_then(|t| roxmltree::Document::parse(t).ok()).ok_or_else(broken)?;
        let root = doc.root_element();
        if !has_name(root, MHL_NS, "hashlist") {
            return Err(broken());
        }
        for hash in child(root, "hashes").into_iter().flat_map(|h| children(h, "hash")) {
            let path = child_text(hash, "path").ok_or_else(broken)?;
            let latest = self.hashes.entry(path.to_owned()).or_default();
            if let Some(xxh128) = child_text(hash, "xxh128") {
                *latest = Some(xxh128.trim().to_ascii_lowercase());
            }
        }
        self.ignore = child(root, "processinfo")
            .and_then(|info| child(info, "ignore"))
            .into_iter()
            .flat_map(|ignore| children(ignore, "pattern"))
            .filter_map(|pattern| pattern.text())
            .map(str::to_owned)
            .collect();
        Ok(())
    }
}

fn load_history(folder: &Path) -> io::Result<History> {
    let mut history = History::default();
    let mut left = ALL_LISTS;
    if !folder.is_dir() {
        return Ok(history);
    }
    let chain = match read_list(&folder.join(CHAIN_FILE), &mut left) {
        Ok(bytes) => parse_chain(&bytes)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let mut seen = HashSet::new();
    for entry in &chain {
        if !seen.insert(&entry.path) {
            return Err(invalid_data(format!("{CHAIN_FILE} 里重复列出了 {}", entry.path)));
        }
        let bytes = read_generation(folder, &entry.path, &mut left)?;
        if c4_id(&bytes) != entry.c4 {
            return Err(invalid_data(format!("MHL 文件与链中的 c4 不符（可能被修改）：{}", entry.path)));
        }
        history.add_generation(&entry.path, &bytes)?;
    }
    drop(seen);
    history.chain = chain;
    adopt_unchained(folder, &mut history, &mut left)?;
    Ok(history)
}

fn read_generation(folder: &Path, name: &str, left: &mut u64) -> io::Result<Vec<u8>> {
    read_list(&folder.join(name), left).map_err(|e| match e.kind() {
        io::ErrorKind::NotFound => invalid_data(format!("链中记录的 MHL 文件不存在：{name}")),
        _ => e,
    })
}

/// A crash between writing the .mhl and the chain leaves a complete .mhl (it was renamed into
/// place) that the chain does not list. Such files numbered above every chain entry are adopted:
/// their c4 is appended to the chain before the new generation, and they count as history, as the
/// official tool also reads every .mhl in the folder. Unlisted files numbered lower cannot come
/// from that crash, so they are refused.
fn adopt_unchained(folder: &Path, history: &mut History, left: &mut u64) -> io::Result<()> {
    let chained_max = highest_number(&history.chain);
    let mut unchained = Vec::new();
    for item in fs::read_dir(folder)? {
        let file_name = item?.file_name();
        let Some(name) = file_name.to_str() else { continue };
        let Some(number) = generation_number(name) else { continue };
        if history.chain.iter().any(|entry| entry.path == name) {
            continue;
        }
        if number <= chained_max {
            return Err(invalid_data(format!("ascmhl 中有不在链里的旧 MHL 文件：{name}")));
        }
        unchained.push((number, name.to_owned()));
    }
    unchained.sort();
    for (number, name) in unchained {
        let bytes = read_generation(folder, &name, left)?;
        history.add_generation(&name, &bytes)?;
        history.chain.push(ChainEntry { c4: c4_id(&bytes), path: name, sequence: Some(number) });
    }
    Ok(())
}

/// Generation number of a file named like the official tool does (`^\d{4,}(_.+)?\.mhl$`).
fn generation_number(name: &str) -> Option<u64> {
    let stem = name.strip_suffix(".mhl")?;
    let digits = stem.bytes().take_while(u8::is_ascii_digit).count();
    let rest = &stem[digits..];
    if name.starts_with("._") || digits < 4 || !(rest.is_empty() || rest.len() > 1 && rest.starts_with('_')) {
        return None;
    }
    stem[..digits].parse().ok()
}

fn highest_number(chain: &[ChainEntry]) -> u64 {
    chain
        .iter()
        .flat_map(|entry| entry.sequence.into_iter().chain(generation_number(&entry.path)))
        .max()
        .unwrap_or(0)
}

fn parse_chain(bytes: &[u8]) -> io::Result<Vec<ChainEntry>> {
    let broken = || invalid_data(format!("{CHAIN_FILE} 损坏"));
    let text = std::str::from_utf8(bytes).map_err(|_| broken())?;
    let doc = Some(text).filter(|t| !is_nested_deeply(t)).and_then(|t| roxmltree::Document::parse(t).ok()).ok_or_else(broken)?;
    let root = doc.root_element();
    if !has_name(root, CHAIN_NS, "ascmhldirectory") {
        return Err(broken());
    }
    let parse_entry = |node: Node| -> io::Result<ChainEntry> {
        let path = child_text(node, "path")
            .filter(|p| !p.is_empty() && !p.contains('/') && *p != "." && *p != "..")
            .ok_or_else(broken)?;
        let c4 = child_text(node, "c4").ok_or_else(broken)?;
        let sequence = node.attribute("sequencenr").map(str::parse).transpose().map_err(|_| broken())?;
        Ok(ChainEntry { path: path.to_owned(), c4: c4.to_owned(), sequence })
    };
    root.children().filter(Node::is_element).map(parse_entry).collect()
}

/// The XML parser calls itself for every level, so a file with very many would crash the app.
/// Up to the first error in the file this sees the same tags as the parser.
fn is_nested_deeply(xml: &str) -> bool {
    const DEEPEST: usize = 100;
    let mut depth = 0_usize;
    let mut rest = xml;
    while let Some(start) = rest.find('<') {
        rest = &rest[start..];
        let special = [("<!--", "-->"), ("<![CDATA[", "]]>"), ("<?", "?>")];
        if let Some((open, close)) = special.into_iter().find(|(open, _)| rest.starts_with(open)) {
            let Some(end) = rest[open.len()..].find(close) else { return false };
            rest = &rest[open.len() + end + close.len()..];
            continue;
        }
        // A ">" inside of quotes does not end the tag.
        let mut quote = None;
        let end = rest.bytes().position(|b| {
            match quote {
                Some(q) if q == b => quote = None,
                None if b == b'"' || b == b'\'' => quote = Some(b),
                _ => {}
            }
            quote.is_none() && b == b'>'
        });
        let Some(end) = end else { return false };
        if rest.starts_with("</") {
            depth = depth.saturating_sub(1);
        } else if !rest[..end].ends_with('/') {
            depth += 1;
        }
        if depth > DEEPEST {
            return true;
        }
        rest = &rest[end + 1..];
    }
    false
}

fn has_name(node: Node, namespace: &str, name: &str) -> bool {
    node.tag_name().namespace() == Some(namespace) && node.tag_name().name() == name
}

fn children<'a, 'i>(node: Node<'a, 'i>, name: &'a str) -> impl Iterator<Item = Node<'a, 'i>> {
    node.children().filter(move |c| c.is_element() && c.tag_name().name() == name)
}

fn child<'a, 'i>(node: Node<'a, 'i>, name: &'a str) -> Option<Node<'a, 'i>> {
    children(node, name).next()
}

fn child_text<'a>(node: Node<'a, '_>, name: &'a str) -> Option<&'a str> {
    child(node, name)?.text()
}

// ---------- ignore patterns ----------

/// Patterns of the latest generation are carried forward (as the official tool does), then ours.
fn ignore_patterns(latest: &[String]) -> Vec<String> {
    let mut patterns: Vec<String> = Vec::new();
    for pattern in latest.iter().map(String::as_str).chain(IGNORE_PATTERNS) {
        if !patterns.iter().any(|p| p == pattern) {
            patterns.push(pattern.to_owned());
        }
    }
    patterns
}

fn is_ignored(path: &str, patterns: &[String]) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    patterns.iter().any(|pattern| pattern_matches(pattern, &parts))
}

/// The gitignore subset the official tool's patterns use: `*`, `?`, `**`, leading and trailing `/`.
fn pattern_matches(pattern: &str, parts: &[&str]) -> bool {
    let (pattern, dir_only) = match pattern.strip_suffix('/') {
        Some(dir) => (dir, true),
        None => (pattern, false),
    };
    // A directory pattern can only match one of the folders above the file.
    let candidates = if dir_only { &parts[..parts.len().saturating_sub(1)] } else { parts };
    let globs: Vec<&str> = if pattern.contains('/') {
        pattern.trim_start_matches('/').split('/').collect()
    } else {
        vec!["**", pattern]
    };
    !pattern.is_empty() && prefix_matches(&globs, candidates)
}

/// Whether `globs` match some first parts of the path. `reached[n]` says that the globs so far can
/// match exactly the first n parts. Steps instead of recursion, as the patterns are not trusted.
fn prefix_matches(globs: &[&str], parts: &[&str]) -> bool {
    let mut reached = vec![false; parts.len() + 1];
    reached[0] = true;
    for glob in globs {
        if *glob == "**" {
            let first = reached.iter().position(|r| *r).unwrap_or(reached.len());
            reached[first..].fill(true);
        } else {
            for n in (0..parts.len()).rev() {
                reached[n + 1] = reached[n] && wildcard_matches(glob, parts[n]);
            }
            reached[0] = false;
        }
        if !reached.contains(&true) {
            return false;
        }
    }
    true
}

/// On a mismatch only the last `*` has to take one more character, so this never explodes.
fn wildcard_matches(glob: &str, name: &str) -> bool {
    let glob: Vec<char> = glob.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut g, mut n) = (0, 0);
    // The last star, and where the text after it is assumed to begin.
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        match glob.get(g) {
            Some('*') => {
                star = Some((g, n));
                g += 1;
            }
            Some(c) if *c == '?' || *c == name[n] => {
                g += 1;
                n += 1;
            }
            _ => {
                let Some((at, start)) = star else { return false };
                star = Some((at, start + 1));
                (g, n) = (at + 1, start + 1);
            }
        }
    }
    glob[g..].iter().all(|c| *c == '*')
}

// ---------- XML output ----------

// Directory hashes and the root hash are left out (both optional in ASCMHL.xsd): they cover every
// file in a folder, and the destination may hold files that are not in `entries`.
fn render_hashlist(
    records: &[Record],
    history: &History,
    patterns: &[String],
    tool_version: &str,
    now: SystemTime,
) -> io::Result<String> {
    let hash_date = local_time(now, true)?;
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<hashlist version=\"2.0\" xmlns=\"urn:ASC:MHL:v2.0\">\n  <creatorinfo>\n");
    xml.push_str(&format!("    <creationdate>{}</creationdate>\n", local_time(now, false)?));
    xml.push_str(&format!("    <hostname>{}</hostname>\n", escape(&hostname()?)));
    xml.push_str(&format!("    <tool version=\"{}\">{TOOL_NAME}</tool>\n", escape(tool_version)));
    xml.push_str("  </creatorinfo>\n  <processinfo>\n    <process>transfer</process>\n    <ignore>\n");
    for pattern in patterns {
        xml.push_str(&format!("      <pattern>{}</pattern>\n", escape(pattern)));
    }
    xml.push_str("    </ignore>\n  </processinfo>\n");
    // <hashes> must not be empty when present.
    if !records.is_empty() {
        xml.push_str("  <hashes>\n");
        for record in records {
            xml.push_str(&render_hash(record, history, &hash_date)?);
        }
        xml.push_str("  </hashes>\n");
    }
    xml.push_str("</hashlist>\n");
    Ok(xml)
}

fn render_hash(record: &Record, history: &History, hash_date: &str) -> io::Result<String> {
    let entry = record.entry;
    let modified = match entry.modified {
        Some(time) => format!(" lastmodificationdate=\"{}\"", local_time(time, false)?),
        None => String::new(),
    };
    let action = history.action(&record.path, &entry.xxh128);
    Ok(format!(
        "    <hash>\n      <path size=\"{}\"{modified}>{}</path>\n      \
         <xxh128 action=\"{action}\" hashdate=\"{hash_date}\">{}</xxh128>\n    </hash>\n",
        entry.bytes,
        escape(&record.path),
        entry.xxh128,
    ))
}

fn render_chain(chain: &[ChainEntry]) -> String {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    xml.push_str("<ascmhldirectory xmlns=\"urn:ASC:MHL:DIRECTORY:v2.0\">\n");
    for entry in chain {
        let sequence = entry.sequence.map(|n| format!(" sequencenr=\"{n}\"")).unwrap_or_default();
        xml.push_str(&format!(
            "  <hashlist{sequence}>\n    <path>{}</path>\n    <c4>{}</c4>\n  </hashlist>\n",
            escape(&entry.path),
            escape(&entry.c4),
        ));
    }
    xml.push_str("</ascmhldirectory>\n");
    xml
}

/// Escapes markup and writes whitespace controls as references so parsers keep them unchanged.
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' => out.push_str("&#9;"),
            '\n' => out.push_str("&#10;"),
            '\r' => out.push_str("&#13;"),
            _ => out.push(c),
        }
    }
    out
}

/// C4 ID: SHA-512 as a base58 number in the C4 alphabet, padded to 88 digits, prefixed "c4".
fn c4_id(bytes: &[u8]) -> String {
    let mut number = Sha512::digest(bytes).to_vec();
    let mut digits = Vec::with_capacity(88);
    while number.iter().any(|&b| b != 0) {
        let mut remainder = 0u32;
        for byte in number.iter_mut() {
            let value = (remainder << 8) | u32::from(*byte);
            *byte = (value / 58) as u8;
            remainder = value % 58;
        }
        digits.push(C4_ALPHABET[remainder as usize]);
    }
    digits.resize(88, b'1');
    let encoded: String = digits.iter().rev().map(|&d| char::from(d)).collect();
    format!("c4{encoded}")
}

// ---------- files, host, time ----------

fn write_atomically(folder: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let (temp, mut file) = create_temporary(folder)?;
    let written = file.write_all(bytes).and_then(|()| file.sync_all());
    let result = written.and_then(|()| fs::rename(&temp, folder.join(name)));
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result?;
    // Not every file system can sync a directory; the rename itself is already atomic.
    if let Ok(dir) = fs::File::open(folder) {
        let _ = dir.sync_all();
    }
    Ok(())
}

fn hostname() -> io::Result<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the pointer and length describe `buf`, which gethostname only writes into.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    Ok(String::from_utf8_lossy(&buf[..len]).chars().filter(|&c| is_xml_char(c)).collect())
}

/// `YYYY-MM-DDThh:mm:ss[.ffffff]±hh:mm` in the local time zone, as the official tool writes dates.
fn local_time(time: SystemTime, with_micros: bool) -> io::Result<String> {
    let (secs, micros) = unix_time(time);
    let local = broken_down(secs, true)?;
    // xs:dateTime offsets have no seconds; historic zones (local mean time) do, so fall back to UTC.
    let (tm, zone) = if local.tm_gmtoff % 60 == 0 {
        let offset = local.tm_gmtoff / 60;
        let sign = if offset < 0 { '-' } else { '+' };
        (local, format!("{sign}{:02}:{:02}", offset.abs() / 60, offset.abs() % 60))
    } else {
        (broken_down(secs, false)?, "Z".to_owned())
    };
    let fraction = if with_micros { format!(".{micros:06}") } else { String::new() };
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{fraction}{zone}",
        i64::from(tm.tm_year) + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
    ))
}

/// UTC time for the file name, e.g. `2026-12-23_090210Z`.
fn utc_stamp(time: SystemTime) -> io::Result<String> {
    let tm = broken_down(unix_time(time).0, false)?;
    Ok(format!(
        "{:04}-{:02}-{:02}_{:02}{:02}{:02}Z",
        i64::from(tm.tm_year) + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
    ))
}

/// Whole seconds since the epoch (floored, also before 1970) and the microseconds within them.
fn unix_time(time: SystemTime) -> (i64, u32) {
    match time.duration_since(UNIX_EPOCH) {
        Ok(after) => (i64::try_from(after.as_secs()).unwrap_or(i64::MAX), after.subsec_micros()),
        Err(e) => {
            let before = e.duration();
            let secs = -i64::try_from(before.as_secs()).unwrap_or(i64::MAX);
            match before.subsec_micros() {
                0 => (secs, 0),
                micros => (secs - 1, 1_000_000 - micros),
            }
        }
    }
}

fn broken_down(secs: i64, local: bool) -> io::Result<libc::tm> {
    let time = secs as libc::time_t;
    // SAFETY: `tm` is plain old data; localtime_r/gmtime_r only read `time` and write into `tm`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let result = unsafe {
        if local {
            libc::localtime_r(&time, &mut tm)
        } else {
            libc::gmtime_r(&time, &mut tm)
        }
    };
    if result.is_null() {
        return Err(invalid_input(format!("无法转换时间：{secs}")));
    }
    Ok(tm)
}

fn invalid_data(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn invalid_input(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    /// 0001_A001_2026-12-23_090210Z.mhl from the reference sample, made by the official ascmhl tool.
    const SAMPLE_MHL: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<hashlist version="2.0" xmlns="urn:ASC:MHL:v2.0">
  <creatorinfo>
    <creationdate>2026-12-23T01:02:10-08:00</creationdate>
    <hostname>mac.lan</hostname>
    <tool version="1.2">ascmhl</tool>
  </creatorinfo>
  <processinfo>
    <process>in-place</process>
    <roothash>
      <content>
        <xxh128 hashdate="2026-12-23T01:02:10.129355-08:00">b1a0b690ea4339c7858db950158c543c</xxh128>
      </content>
      <structure>
        <xxh128 hashdate="2026-12-23T01:02:10.129355-08:00">429e3e65bec7b17fe8d38283c597359d</xxh128>
      </structure>
    </roothash>
    <ignore>
      <pattern>.DS_Store</pattern>
      <pattern>ascmhl</pattern>
      <pattern>ascmhl/</pattern>
    </ignore>
  </processinfo>
  <hashes>
    <hash>
      <path size="3" lastmodificationdate="2026-12-23T01:02:10-08:00">Clips/c1.mov</path>
      <xxh128 action="original" hashdate="2026-12-23T01:02:10.129223-08:00">e33fac0385e4dea40074b275984cb502</xxh128>
    </hash>
    <hash>
      <path size="3" lastmodificationdate="2026-12-23T01:02:10-08:00">Clips/c2.mov</path>
      <xxh128 action="original" hashdate="2026-12-23T01:02:10.129276-08:00">7004cbe5d2b3acd970b9fd7e5846257f</xxh128>
    </hash>
    <directoryhash>
      <path lastmodificationdate="2026-12-23T01:02:10-08:00">Clips</path>
      <content>
        <xxh128 hashdate="2026-12-23T01:02:10.129296-08:00">183b15928e79c7f6cba67c5a9d9baf0c</xxh128>
      </content>
      <structure>
        <xxh128 hashdate="2026-12-23T01:02:10.129296-08:00">b83489e951cccdeb46aff5fac33fead4</xxh128>
      </structure>
    </directoryhash>
    <directoryhash>
      <path lastmodificationdate="2026-12-23T01:02:10-08:00">empty</path>
      <content>
        <xxh128 hashdate="2026-12-23T01:02:10.129335-08:00">99aa06d3014798d86001c324468d497f</xxh128>
      </content>
      <structure>
        <xxh128 hashdate="2026-12-23T01:02:10.129335-08:00">99aa06d3014798d86001c324468d497f</xxh128>
      </structure>
    </directoryhash>
  </hashes>
</hashlist>
"#;

    const HASH_A: &str = "e33fac0385e4dea40074b275984cb502";
    const HASH_B: &str = "7004cbe5d2b3acd970b9fd7e5846257f";

    fn test_root(name: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/mhl-tests").join(name).join("CARD");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn entry(path: &str, xxh128: &str) -> Entry {
        Entry { relative: PathBuf::from(path), bytes: 3, modified: Some(SystemTime::now()), xxh128: xxh128.to_owned() }
    }

    fn actions(mhl: &Path) -> Vec<(String, String)> {
        let text = fs::read_to_string(mhl).unwrap();
        let doc = roxmltree::Document::parse(&text).unwrap();
        doc.descendants()
            .filter(|n| n.has_tag_name("hash"))
            .map(|h| {
                let path = child_text(h, "path").unwrap().to_owned();
                (path, child(h, "xxh128").unwrap().attribute("action").unwrap().to_owned())
            })
            .collect()
    }

    fn folder_snapshot(root: &Path) -> Vec<(String, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(root.join(FOLDER))
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (e.file_name().to_string_lossy().into_owned(), fs::read(e.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    #[test]
    fn c4_matches_reference_sample() {
        assert_eq!(
            c4_id(SAMPLE_MHL.as_bytes()),
            "c41QGPk9jTTHDdvjS9TG4EscZPSRQkMULdzPH15dMWkqEqTWHxUfXfpUqcTjnLgzRsnBH5xHLAdXMiDb6SU4xShQ1G"
        );
        assert_eq!(c4_id(b"").len(), 90);
    }

    #[test]
    fn escapes_markup_and_whitespace_controls() {
        assert_eq!(escape("a&b<c>\"d'e"), "a&amp;b&lt;c&gt;&quot;d&apos;e");
        assert_eq!(escape("x\ty\nz\r"), "x&#9;y&#10;z&#13;");
        assert_eq!(escape("片段 1.mov"), "片段 1.mov");
    }

    #[test]
    fn rejects_bad_paths() {
        let non_utf8 = Path::new(OsStr::from_bytes(b"Clips/\xff.mov"));
        for path in [non_utf8, Path::new("a\u{1}b"), Path::new("../x"), Path::new("/abs"), Path::new(".")] {
            assert_eq!(posix_path(path).unwrap_err().kind(), io::ErrorKind::InvalidData, "{path:?}");
        }
        assert_eq!(posix_path(Path::new("./A/b & c.mov")).unwrap(), "A/b & c.mov");
    }

    #[test]
    fn ignore_patterns_skip_reports_and_appledouble() {
        let patterns = ignore_patterns(&[]);
        for path in ["._c1.mov", "Clips/.DS_Store", "GuardianCopy 报告/r.txt", "x/ascmhl/a.mhl", ".guardiancopy-reports/a"] {
            assert!(is_ignored(path, &patterns), "{path}");
        }
        for path in ["Clips/c1.mov", "ascmhl.mov", "a._b"] {
            assert!(!is_ignored(path, &patterns), "{path}");
        }
        assert!(pattern_matches("/Clips/*.tmp", &["Clips", "x.tmp"]));
        assert!(!pattern_matches("/Clips/*.tmp", &["Other", "Clips", "x.tmp"]));
    }

    #[test]
    fn wildcards_match_like_before() {
        for (glob, name, expected) in [
            ("*", "", true),
            ("a*b*c", "axxbyybc", true),
            ("a*b*c", "axxbyyb", false),
            ("*.t?p", "x.tmp", true),
            ("?", "", false),
            ("片*", "片段", true),
            ("ab", "abc", false),
            ("*ab", "aab", true),
        ] {
            assert_eq!(wildcard_matches(glob, name), expected, "{glob} {name}");
        }
        for (pattern, path, expected) in [
            ("a/**/c", "a/c", true),
            ("a/**/c", "a/b/b/c/d", true),
            ("a/**/c", "b/a/c", false),
            ("**/b/", "a/b", false),
            ("**/b/", "a/b/c", true),
            ("a/b/c", "a/b", false),
        ] {
            assert_eq!(is_ignored(path, &[pattern.to_owned()]), expected, "{pattern} {path}");
        }
    }

    #[test]
    fn hostile_history_neither_hangs_nor_crashes() {
        let started = std::time::Instant::now();
        assert!(!is_ignored(&"a".repeat(250), &[format!("{}b", "*a".repeat(100))]));
        assert!(!is_ignored("a/b", &[format!("{}x", "**/".repeat(200_000))]));
        assert!(started.elapsed().as_secs() < 5);

        let list = |inside: &str| format!("<hashlist xmlns=\"{MHL_NS}\">{inside}</hashlist>");
        let pattern = format!("<pattern>{}</pattern>", "*a".repeat(LONGEST_PATTERNS));
        let long = list(&format!("<processinfo><ignore>{pattern}</ignore></processinfo>"));
        for (name, content) in [("long", long), ("deep", list(&"<a>".repeat(200_000)))] {
            let root = test_root(name);
            fs::create_dir(root.join(FOLDER)).unwrap();
            fs::write(root.join(FOLDER).join("0001_CARD.mhl"), content).unwrap();
            assert!(write_generation(&root, &[entry("a.mov", HASH_A)], "1.0", SystemTime::now()).is_err(), "{name}");
        }
        let root = test_root("repeated");
        let first = write_generation(&root, &[entry("a.mov", HASH_A)], "1.0", SystemTime::now()).unwrap();
        let path = first.file_name().unwrap().to_str().unwrap();
        let c4 = c4_id(&fs::read(&first).unwrap());
        let again = || ChainEntry { path: path.to_owned(), c4: c4.clone(), sequence: Some(1) };
        fs::write(root.join(FOLDER).join(CHAIN_FILE), render_chain(&[again(), again()])).unwrap();
        assert!(write_generation(&root, &[entry("a.mov", HASH_A)], "1.0", SystemTime::now()).is_err());

        assert!(is_nested_deeply(&"<a b='/>'><!-- </a> --><?x </a>?><![CDATA[</a>]]>".repeat(101)));
        assert!(!is_nested_deeply(&"<a b='>'/><c>x</c>".repeat(1000)) && !is_nested_deeply(SAMPLE_MHL));

        let root = test_root("linked");
        let elsewhere = test_root("linked-elsewhere");
        std::os::unix::fs::symlink(&elsewhere, root.join(FOLDER)).unwrap();
        assert!(write_generation(&root, &[entry("a.mov", HASH_A)], "1.0", SystemTime::now()).is_err());
        assert_eq!(fs::read_dir(elsewhere).unwrap().count(), 0);
    }

    #[test]
    fn second_generation_marks_original_verified_failed() {
        let root = test_root("second");
        let first = write_generation(&root, &[entry("Clips/a.mov", HASH_A), entry("Clips/b.mov", HASH_A)], "1.0", SystemTime::now()).unwrap();
        assert!(first.file_name().unwrap().to_str().unwrap().starts_with("0001_CARD_"));
        let entries = [entry("Clips/a.mov", HASH_A), entry("Clips/b.mov", HASH_B), entry("Clips/c.mov", HASH_B), entry("._x", HASH_B)];
        let second = write_generation(&root, &entries, "1.0", SystemTime::now()).unwrap();
        assert!(second.file_name().unwrap().to_str().unwrap().starts_with("0002_CARD_"));
        let expected = [("Clips/a.mov", "verified"), ("Clips/b.mov", "failed"), ("Clips/c.mov", "original")];
        let expected: Vec<_> = expected.iter().map(|(p, a)| (p.to_string(), a.to_string())).collect();
        assert_eq!(actions(&second), expected);

        let chain = fs::read_to_string(root.join(FOLDER).join(CHAIN_FILE)).unwrap();
        assert!(chain.contains("sequencenr=\"2\""));
        assert!(chain.contains(&c4_id(&fs::read(&second).unwrap())));
    }

    #[test]
    fn earlier_generation_with_other_format_only_gives_original() {
        let root = test_root("other-format");
        let folder = root.join(FOLDER);
        fs::create_dir(&folder).unwrap();
        let md5_only = SAMPLE_MHL.replace("<xxh128 action=\"original\"", "<md5 action=\"original\"").replace("</xxh128>\n    </hash>", "</md5>\n    </hash>");
        fs::write(folder.join("0001_CARD_2026-12-23_090210Z.mhl"), &md5_only).unwrap();
        let chain = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ascmhldirectory xmlns=\"{CHAIN_NS}\">\n  <hashlist sequencenr=\"1\">\n    <path>0001_CARD_2026-12-23_090210Z.mhl</path>\n    <c4>{}</c4>\n  </hashlist>\n</ascmhldirectory>\n",
            c4_id(md5_only.as_bytes())
        );
        fs::write(folder.join(CHAIN_FILE), chain).unwrap();
        let second = write_generation(&root, &[entry("Clips/c1.mov", HASH_A)], "1.0", SystemTime::now()).unwrap();
        assert_eq!(actions(&second), vec![("Clips/c1.mov".to_owned(), "original".to_owned())]);
    }

    #[test]
    fn tampered_earlier_generation_is_refused_and_nothing_written() {
        let root = test_root("tampered");
        let first = write_generation(&root, &[entry("a.mov", HASH_A)], "1.0", SystemTime::now()).unwrap();
        let tampered = fs::read_to_string(&first).unwrap().replace(HASH_A, HASH_B);
        fs::write(&first, tampered).unwrap();
        let before = folder_snapshot(&root);
        let error = write_generation(&root, &[entry("a.mov", HASH_A)], "1.0", SystemTime::now()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(folder_snapshot(&root), before);

        fs::remove_file(&first).unwrap();
        let error = write_generation(&root, &[entry("a.mov", HASH_A)], "1.0", SystemTime::now()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn broken_xml_is_refused() {
        let root = test_root("broken");
        let first = write_generation(&root, &[entry("a.mov", HASH_A)], "1.0", SystemTime::now()).unwrap();
        let broken = "<hashlist";
        fs::write(&first, broken).unwrap();
        let chain = render_chain(&[ChainEntry { path: first.file_name().unwrap().to_str().unwrap().to_owned(), c4: c4_id(broken.as_bytes()), sequence: Some(1) }]);
        fs::write(root.join(FOLDER).join(CHAIN_FILE), chain).unwrap();
        let error = write_generation(&root, &[entry("a.mov", HASH_A)], "1.0", SystemTime::now()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("XML 损坏"));
    }

    #[test]
    fn generation_missing_from_chain_after_crash_is_adopted() {
        let root = test_root("crash");
        let first = write_generation(&root, &[entry("a.mov", HASH_A)], "1.0", SystemTime::now()).unwrap();
        fs::remove_file(root.join(FOLDER).join(CHAIN_FILE)).unwrap();
        let second = write_generation(&root, &[entry("a.mov", HASH_A)], "1.0", SystemTime::now()).unwrap();
        assert_eq!(actions(&second), vec![("a.mov".to_owned(), "verified".to_owned())]);
        let chain = fs::read_to_string(root.join(FOLDER).join(CHAIN_FILE)).unwrap();
        assert!(chain.contains(&c4_id(&fs::read(&first).unwrap())));
        assert!(chain.contains("sequencenr=\"2\""));
    }

    #[test]
    fn duplicate_and_bad_hashes_are_rejected() {
        let root = test_root("duplicates");
        let duplicate = [entry("a.mov", HASH_A), entry("./a.mov", HASH_A)];
        assert_eq!(write_generation(&root, &duplicate, "1.0", SystemTime::now()).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let upper = [entry("a.mov", &HASH_A.to_uppercase())];
        assert_eq!(write_generation(&root, &upper, "1.0", SystemTime::now()).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(!root.join(FOLDER).exists());
    }

    #[test]
    fn dates_use_local_offset_and_file_names_utc() {
        let time = UNIX_EPOCH + std::time::Duration::from_micros(1_798_016_530_129_355);
        let local = local_time(time, true).unwrap();
        assert_eq!(local.len(), "2026-12-23T01:02:10.129355-08:00".len());
        assert!(local.contains(".129355"));
        assert_eq!(utc_stamp(time).unwrap(), "2026-12-23_090210Z");
        assert_eq!(generation_number("0012_CARD_x.mhl"), Some(12));
        assert_eq!(generation_number("012_CARD.mhl"), None);
        assert_eq!(generation_number("._0001_CARD.mhl"), None);
    }
}
