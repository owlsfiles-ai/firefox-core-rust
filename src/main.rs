//! Clean-room browser-core seed: URL policy, HTML text/link extraction,
//! session history. NOT a full browser: no JS, no TLS, no networking,
//! no layout/paint. Inspired by Firefox architecture (reader mode,
//! tracking protection, containers) — not affiliated with Mozilla.
use std::env;
use std::fs;
use std::process::ExitCode;

mod gui;

pub const MAX_INPUT: usize = 2_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Url {
    pub scheme: String,
    pub host: String,
    pub port: Option<u16>,
    pub path: String,
    pub query: Option<String>,
    pub fragment: Option<String>,
}

fn dangerous_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            | '\u{200b}'..='\u{200f}' | '\u{feff}' | '\\')
}

pub fn decode_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let Some(end) = tail.find(';').filter(|&e| e <= 12) else {
            out.push('&');
            rest = &rest[i + 1..];
            continue;
        };
        let ent = &tail[1..end];
        let decoded: Option<String> = match ent {
            "amp" => Some("&".into()),
            "lt" => Some("<".into()),
            "gt" => Some(">".into()),
            "quot" => Some("\"".into()),
            "apos" => Some("'".into()),
            "nbsp" => Some(" ".into()),
            _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                u32::from_str_radix(&ent[2..], 16).ok().and_then(char::from_u32).map(|c| c.to_string())
            }
            _ if ent.starts_with('#') => {
                ent[1..].parse::<u32>().ok().and_then(char::from_u32).map(|c| c.to_string())
            }
            _ => None,
        };
        match decoded {
            Some(d) => { out.push_str(&d); rest = &tail[end + 1..]; }
            None => { out.push('&'); rest = &rest[i + 1..]; }
        }
    }
    out.push_str(rest);
    out
}

fn is_private_host(host: &str) -> bool {
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
        return true;
    }
    // Numeric IP spellings (decimal/hex/octal single number, short forms)
    let labels: Vec<&str> = host.split('.').collect();
    let numeric = labels.iter().all(|l| {
        !l.is_empty()
            && (l.chars().all(|c| c.is_ascii_digit())
                || (l.len() > 2 && (l.starts_with("0x") || l.starts_with("0X"))
                    && l[2..].chars().all(|c| c.is_ascii_hexdigit())))
    });
    if numeric {
        if labels.len() != 4 { return true; } // 127.1, 2130706433, 0x7f.0.0.1 style
        let oct: Vec<Option<u32>> = labels.iter().map(|l| {
            if l.starts_with("0x") || l.starts_with("0X") { return None; }
            if l.len() > 1 && l.starts_with('0') { return None; } // octal-looking
            l.parse().ok()
        }).collect();
        if oct.iter().any(|o| o.is_none() || o.unwrap() > 255) { return true; }
        let (a, b) = (oct[0].unwrap(), oct[1].unwrap());
        return a == 127 || a == 10 || a == 0
            || (a == 192 && b == 168) || (a == 172 && (16..=31).contains(&b))
            || (a == 169 && b == 254) || a >= 224;
    }
    false
}

fn normalize_path(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => { parts.pop(); }
            s => parts.push(s),
        }
    }
    let mut out = String::from("/");
    out.push_str(&parts.join("/"));
    if (path.ends_with('/') || path.ends_with("/.") || path.ends_with("/.."))
        && !out.ends_with('/') {
        out.push('/');
    }
    out
}

pub fn parse_url(input: &str) -> Result<Url, String> {
    let s = input.trim();
    if s.is_empty() { return Err("empty URL".into()); }
    if s.chars().any(dangerous_char) || s.contains(' ') {
        return Err("control/bidi/backslash/space in URL".into());
    }
    let lower = s.to_ascii_lowercase();
    for bad in ["%00", "%0d", "%0a", "%09"] {
        if lower.contains(bad) { return Err("encoded control in URL".into()); }
    }
    let Some(colon) = s.find(':') else { return Err("missing scheme".into()) };
    let scheme = s[..colon].to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("scheme not allowed: {scheme}"));
    }
    let rest = s[colon + 1..].strip_prefix("//").ok_or("expected // after scheme")?;
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.contains('@') {
        return Err("credentials in URL are rejected".into());
    }
    let (host_raw, port) = if let Some(stripped) = authority.strip_prefix('[') {
        let Some(close) = stripped.find(']') else { return Err("bad IPv6 host".into()) };
        let ip = &stripped[..close];
        let ip_l = ip.to_ascii_lowercase();
        if ip_l == "::1" || ip_l == "::" || ip_l.starts_with("fe8") || ip_l.starts_with("fe9")
            || ip_l.starts_with("fea") || ip_l.starts_with("feb")
            || ip_l.starts_with("fc") || ip_l.starts_with("fd")
            || ip_l.contains("::ffff:127.") || ip_l.contains("::ffff:10.")
            || ip_l.contains("::ffff:192.168.") {
            return Err("private/loopback IPv6 host".into());
        }
        let after = &stripped[close + 1..];
        let port = if after.is_empty() { None }
            else if let Some(p) = after.strip_prefix(':') { Some(parse_port(p)?) }
            else { return Err("bad authority".into()) };
        (format!("[{ip_l}]"), port)
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                (h.to_string(), Some(parse_port(p)?))
            }
            _ if authority.contains(':') => return Err("bad port".into()),
            _ => (authority.to_string(), None),
        }
    };
    let host = host_raw.trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() { return Err("empty host".into()); }
    if !host.starts_with('[') {
        if !host.is_ascii() {
            return Err("non-ASCII host: use punycode (xn--) so the real host is visible".into());
        }
        if host.contains('%') || host.contains('_')
            || host.split('.').any(|l| l.is_empty() || l.starts_with('-') || l.ends_with('-')
                || !l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')) {
            return Err("invalid host label".into());
        }
        if is_private_host(&host) {
            return Err("private/loopback host rejected (SSRF guard)".into());
        }
    }
    let port = match (scheme.as_str(), port) {
        ("http", Some(80)) | ("https", Some(443)) => None,
        _ => port,
    };
    let tail = &rest[auth_end..];
    let (before_frag, fragment) = match tail.split_once('#') {
        Some((b, f)) => (b, Some(f.to_string())),
        None => (tail, None),
    };
    let (path_raw, query) = match before_frag.split_once('?') {
        Some((p, q)) => (p, Some(q.to_string())),
        None => (before_frag, None),
    };
    Ok(Url {
        scheme, host, port,
        path: normalize_path(if path_raw.is_empty() { "/" } else { path_raw }),
        query, fragment,
    })
}

fn parse_port(p: &str) -> Result<u16, String> {
    let n: u32 = p.parse().map_err(|_| "bad port".to_string())?;
    if n == 0 || n > 65535 { return Err("port out of range".into()); }
    Ok(n as u16)
}

impl Url {
    pub fn serialize(&self) -> String {
        let mut s = format!("{}://{}", self.scheme, self.host);
        if let Some(p) = self.port { s.push_str(&format!(":{p}")); }
        s.push_str(&self.path);
        if let Some(q) = &self.query { s.push('?'); s.push_str(q); }
        if let Some(f) = &self.fragment { s.push('#'); s.push_str(f); }
        s
    }
    pub fn origin(&self) -> String {
        let mut s = format!("{}://{}", self.scheme, self.host);
        if let Some(p) = self.port { s.push_str(&format!(":{p}")); }
        s
    }
    /// Firefox-style innovation: strip known tracking parameters and
    /// report what was removed instead of silently rewriting.
    pub fn strip_tracking(&self) -> (Url, Vec<String>) {
        let mut removed = Vec::new();
        let mut u = self.clone();
        if let Some(q) = &self.query {
            let kept: Vec<&str> = q.split('&').filter(|kv| {
                let key = kv.split('=').next().unwrap_or("").to_ascii_lowercase();
                let track = key.starts_with("utm_")
                    || matches!(key.as_str(), "fbclid" | "gclid" | "msclkid" | "mc_cid" | "igshid");
                if track { removed.push(key); }
                !track
            }).collect();
            u.query = if kept.is_empty() { None } else { Some(kept.join("&")) };
        }
        (u, removed)
    }
}

pub fn resolve(base: &Url, href_raw: &str) -> Result<Url, String> {
    let href = decode_entities(href_raw);
    let href = href.trim();
    if href.chars().any(dangerous_char) {
        return Err("control/bidi/backslash in href".into());
    }
    if href.is_empty() { return Ok(base.clone()); }
    if let Some(colon) = href.find(':') {
        let cand = &href[..colon];
        if !cand.is_empty() && cand.chars().all(|c| c.is_ascii_alphanumeric() || "+-.".contains(c))
            && cand.chars().next().unwrap().is_ascii_alphabetic() {
            return parse_url(href); // scheme allowlist inside
        }
    }
    if let Some(rest) = href.strip_prefix("//") {
        return parse_url(&format!("{}://{}", base.scheme, rest));
    }
    let mut u = base.clone();
    if let Some(f) = href.strip_prefix('#') {
        u.fragment = Some(f.to_string());
        return Ok(u);
    }
    let (path_part, query, fragment) = split_tail(href);
    u.query = query;
    u.fragment = fragment;
    if path_part.starts_with('/') {
        u.path = normalize_path(path_part);
    } else if path_part.is_empty() {
        // query-only reference keeps base path
    } else {
        let dir = match base.path.rfind('/') {
            Some(i) => &base.path[..=i],
            None => "/",
        };
        u.path = normalize_path(&format!("{dir}{path_part}"));
    }
    Ok(u)
}

fn split_tail(href: &str) -> (&str, Option<String>, Option<String>) {
    let (before, fragment) = match href.split_once('#') {
        Some((b, f)) => (b, Some(f.to_string())),
        None => (href, None),
    };
    match before.split_once('?') {
        Some((p, q)) => (p, Some(q.to_string()), fragment),
        None => (before, None, fragment),
    }
}

/// Session history with forward-truncation, like a real browser.
#[derive(Debug, Default)]
pub struct History {
    entries: Vec<Url>,
    index: Option<usize>,
}
impl History {
    pub fn push(&mut self, url: Url) {
        if let Some(i) = self.index { self.entries.truncate(i + 1); }
        self.entries.push(url);
        self.index = Some(self.entries.len() - 1);
    }
    pub fn back(&mut self) -> Option<&Url> {
        let i = self.index?;
        if i == 0 { return self.current(); }
        self.index = Some(i - 1);
        self.current()
    }
    pub fn forward(&mut self) -> Option<&Url> {
        let i = self.index?;
        if i + 1 < self.entries.len() { self.index = Some(i + 1); }
        self.current()
    }
    pub fn current(&self) -> Option<&Url> { self.index.map(|i| &self.entries[i]) }
}

const SKIP_BLOCKS: &[&str] = &["script", "style", "iframe", "object", "embed",
    "noscript", "svg", "math", "template", "form", "button", "select", "textarea"];
const BLOCK_TAGS: &[&str] = &["p", "div", "section", "article", "header", "footer",
    "li", "ul", "ol", "tr", "h1", "h2", "h3", "h4", "h5", "h6", "blockquote", "pre", "br", "hr"];

fn tag_name(tag: &str) -> String {
    tag.trim_start_matches('/')
        .split(|c: char| c.is_whitespace() || c == '/' || c == '>')
        .next().unwrap_or("").to_ascii_lowercase()
}

/// Reader-mode text extraction. Foreign content (svg/math), scripts,
/// forms and event-handler markup never become text or links.
pub fn render_text(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    let mut skip: Option<String> = None;
    while let Some(lt) = rest.find('<') {
        if skip.is_none() { out.push_str(&decode_entities(&rest[..lt])); }
        let tail = &rest[lt..];
        if let Some(comment) = tail.strip_prefix("<!--") {
            match comment.find("-->") {
                Some(e) => { rest = &comment[e + 3..]; continue; }
                None => break,
            }
        }
        let Some(gt) = tail.find('>') else { break };
        let tag = &tail[1..gt];
        let name = tag_name(tag);
        let closing = tag.trim_start().starts_with('/');
        match &skip {
            Some(s) if closing && &name == s => skip = None,
            Some(_) => {}
            None if !closing && SKIP_BLOCKS.contains(&name.as_str()) => {
                if !tag.trim_end().ends_with('/') { skip = Some(name); }
            }
            None if BLOCK_TAGS.contains(&name.as_str()) => out.push('\n'),
            None => {}
        }
        rest = &tail[gt + 1..];
    }
    if skip.is_none() { out.push_str(&decode_entities(rest)); }
    let mut lines: Vec<String> = Vec::new();
    for line in out.lines() {
        let clean = line.split_whitespace().collect::<Vec<_>>().join(" ");
        if !clean.is_empty() { lines.push(clean); }
    }
    lines.join("\n")
}

pub fn extract_title(html: &str) -> Option<String> {
    let lower = html.to_ascii_lowercase();
    let start = lower.find("<title")?;
    let open_end = lower[start..].find('>')? + start + 1;
    let close = lower[open_end..].find("</title")? + open_end;
    let title = decode_entities(&html[open_end..close]);
    let title = title.split_whitespace().collect::<Vec<_>>().join(" ");
    if title.is_empty() { None } else { Some(title) }
}

/// First href per <a> wins (browser behaviour); entities decoded before
/// the scheme check, so `javas&#x09;cript:` cannot slip through.
pub fn extract_links(html: &str, base: &Url) -> Vec<Result<Url, String>> {
    let lower = html.to_ascii_lowercase();
    let mut links = Vec::new();
    let mut pos = 0;
    while let Some(rel) = lower[pos..].find("<a") {
        let start = pos + rel;
        let after = start + 2;
        if after < lower.len() && !matches!(lower.as_bytes()[after], b' ' | b'\t' | b'\n' | b'>' | b'/') {
            pos = after;
            continue;
        }
        let Some(gt_rel) = lower[start..].find('>') else { break };
        let tag = &html[start..start + gt_rel];
        let tag_lower = tag.to_ascii_lowercase();
        if let Some(h) = tag_lower.find("href") {
            let after_href = &tag[h + 4..];
            if let Some(eq) = after_href.find('=') {
                let v = after_href[eq + 1..].trim_start();
                let value = if let Some(q) = v.chars().next().filter(|c| *c == '"' || *c == '\'') {
                    let inner = &v[1..];
                    inner.split(q).next().unwrap_or("")
                } else {
                    v.split(|c: char| c.is_whitespace()).next().unwrap_or("")
                };
                links.push(resolve(base, value));
                if links.len() >= 500 { break; }
            }
        }
        pos = start + gt_rel + 1;
    }
    links
}

fn read_capped(path: &str) -> Result<String, String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    if bytes.len() > MAX_INPUT { return Err("input exceeds 2 MB cap".into()); }
    String::from_utf8(bytes).map_err(|_| "input is not valid UTF-8".to_string())
}


/// v0.2 on the shoulders of giants: real fetch (reqwest + system TLS),
/// real DOM (scraper/html5ever, Servo lineage), real JS (Boa).
/// Still no CSS layout, images, or window — a working text browser.
fn run_js(code: &str) -> Result<String, String> {
    let mut ctx = boa_engine::Context::default();
    ctx.eval(boa_engine::Source::from_bytes(
        "globalThis.__log=[];globalThis.console={log:(...a)=>__log.push(a.join(' '))};"))
        .map_err(|e| e.to_string())?;
    let v = ctx.eval(boa_engine::Source::from_bytes(code)).map_err(|e| e.to_string())?;
    let log = ctx.eval(boa_engine::Source::from_bytes("__log.join('\n')"))
        .map(|v| v.display().to_string()).unwrap_or_default();
    let log = log.trim_matches('"').replace("\n", "\n");
    Ok(if log.is_empty() { v.display().to_string() }
       else { format!("{log}\n=> {}", v.display()) })
}
fn browse(raw: &str) -> Result<(), String> {
    let u = parse_url(raw)?;
    let url = u.serialize();
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(30))
        .user_agent("owlsfiles-browser-core/0.2")
        .build().map_err(|e| e.to_string())?;
    let resp = client.get(&url).send().map_err(|e| e.to_string())?;
    let status = resp.status();
    let final_url = resp.url().to_string();
    let html = resp.text().map_err(|e| e.to_string())?;
    if html.len() > MAX_INPUT * 4 { return Err("page exceeds size cap".into()); }
    let doc = scraper::Html::parse_document(&html);
    println!("{status} {final_url}");
    if let Ok(sel) = scraper::Selector::parse("title") {
        if let Some(t) = doc.select(&sel).next() {
            println!("# {}", t.text().collect::<String>().trim());
        }
    }
    println!("\n{}", render_text(&html));
    let links = extract_links(&html, &u);
    if !links.is_empty() {
        println!("\nLinks:");
        for (i, l) in links.iter().enumerate() {
            match l { Ok(x) => println!("[{}] {}", i + 1, x.serialize()),
                      Err(e) => println!("[{}] BLOCKED ({e})", i + 1) }
        }
    }
    if let Ok(sel) = scraper::Selector::parse("script:not([src])") {
        for (i, s) in doc.select(&sel).enumerate() {
            let code: String = s.text().collect();
            if code.trim().is_empty() { continue; }
            match run_js(&code) {
                Ok(out) => println!("\n[script {}] {out}", i + 1),
                Err(e) => println!("\n[script {} error] {e}", i + 1),
            }
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = args.first().map(|s| s.as_str()).unwrap_or("");
    let gui_cfg = gui::Config {
        name: "Firefox Core — متصفح فايرفوكس النواة",
        id: "firefox-core-rust",
        tracking_protection: true,
        site_isolation: false,
        version: "0.3.0",
    };
    match cmd {
        "" => return gui::run(gui_cfg, None),
        "gui" => return gui::run(gui_cfg, args.get(1).cloned()),
        c if c.starts_with("http://") || c.starts_with("https://") || c.contains('.') && !c.contains('/') => {
            return gui::run(gui_cfg, Some(args[0].clone()));
        }
        "url" if args.len() == 2 => match parse_url(&args[1]) {
            Ok(u) => {
                let (clean, removed) = u.strip_tracking();
                println!("ok: {}", clean.serialize());
                println!("origin: {}", clean.origin());
                if !removed.is_empty() {
                    println!("tracking parameters removed: {}", removed.join(", "));
                }
                ExitCode::SUCCESS
            }
            Err(e) => { eprintln!("rejected: {e}"); ExitCode::FAILURE }
        },
        "render" if args.len() >= 2 => match read_capped(&args[1]) {
            Ok(html) => {
                if let Some(t) = extract_title(&html) { println!("# {t}\n"); }
                println!("{}", render_text(&html));
                ExitCode::SUCCESS
            }
            Err(e) => { eprintln!("error: {e}"); ExitCode::FAILURE }
        },
        "links" if args.len() == 3 => {
            let base = match parse_url(&args[2]) {
                Ok(b) => b,
                Err(e) => { eprintln!("rejected base: {e}"); return ExitCode::FAILURE; }
            };
            match read_capped(&args[1]) {
                Ok(html) => {
                    for link in extract_links(&html, &base) {
                        match link {
                            Ok(u) => println!("{}", u.serialize()),
                            Err(e) => println!("BLOCKED ({e})"),
                        }
                    }
                    ExitCode::SUCCESS
                }
                Err(e) => { eprintln!("error: {e}"); ExitCode::FAILURE }
            }
        }
        "browse" if args.len() == 2 => match browse(&args[1]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => { eprintln!("error: {e}"); ExitCode::FAILURE }
        },
        "js" if args.len() == 2 => match run_js(&args[1]) {
            Ok(out) => { println!("{out}"); ExitCode::SUCCESS }
            Err(e) => { eprintln!("js error: {e}"); ExitCode::FAILURE }
        },
        _ => {
            eprintln!("firefox-core-rust 0.3.0 (graphical browser; no args = GUI)");
            eprintln!("usage: firefox-core-rust browse <url> | js <expr> | url <url> | render <file.html> | links <file.html> <base-url>");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn ok(u: &str) -> Url { parse_url(u).unwrap() }

    #[test]
    fn normalizes_case_port_and_dots() {
        assert_eq!(ok("HTTPS://Example.COM:443/a/../b/./c").serialize(),
                   "https://example.com/b/c");
    }
    #[test]
    fn rejects_dangerous_schemes_and_controls() {
        for u in ["javascript:alert(1)", "java\tscript:alert(1)", " javascript:x",
                  "data:text/html,<script>", "file:///etc/passwd", "vbscript:x"] {
            assert!(parse_url(u).is_err(), "{u}");
        }
    }
    #[test]
    fn rejects_credentials_and_private_hosts() {
        for u in ["https://trusted.example@evil.example/", "http://127.0.0.1/",
                  "http://127.1/", "http://2130706433/", "http://0x7f.0.0.1/",
                  "http://0177.0.0.1/", "http://[::ffff:127.0.0.1]/",
                  "http://169.254.169.254/latest/meta-data/", "http://localhost/",
                  "https://example.com\\@evil.example/"] {
            assert!(parse_url(u).is_err(), "{u}");
        }
    }
    #[test]
    fn rejects_bidi_and_bad_ports() {
        assert!(parse_url("https://example.com/\u{202e}fdp.exe").is_err());
        assert!(parse_url("https://example.com:65536/").is_err());
        assert!(parse_url("https://example.com:0/").is_err());
    }
    #[test]
    fn tracking_parameters_stripped_and_reported() {
        let (clean, removed) = ok("https://example.com/a?utm_source=x&id=7&fbclid=y")
            .strip_tracking();
        assert_eq!(clean.serialize(), "https://example.com/a?id=7");
        assert_eq!(removed.len(), 2);
    }
    #[test]
    fn resolves_relative_and_protocol_relative() {
        let base = ok("https://example.com/a/b/page.html");
        assert_eq!(resolve(&base, "../c").unwrap().serialize(), "https://example.com/a/c");
        assert_eq!(resolve(&base, "//cdn.example.net/x").unwrap().host, "cdn.example.net");
        assert!(resolve(&base, "javascript:alert(1)").is_err());
    }
    #[test]
    fn entity_encoded_javascript_link_blocked() {
        let base = ok("https://example.com/");
        let links = extract_links(
            "<a href=\"javas&#x09;cript:alert(1)\">x</a><a href=\"/ok\">y</a>", &base);
        assert!(links[0].is_err());
        assert_eq!(links[1].as_ref().unwrap().serialize(), "https://example.com/ok");
    }
    #[test]
    fn reader_mode_drops_script_svg_and_forms() {
        let html = "<title>T &amp; C</title><h1>Hello</h1><script>alert(1)</script>\
                    <svg><animate onbegin=alert(1)></svg><form><button>Send</button></form>\
                    <p>World مرحبا</p>";
        let text = render_text(html);
        assert!(text.contains("Hello") && text.contains("World مرحبا"));
        assert!(!text.contains("alert") && !text.contains("Send"));
        assert_eq!(extract_title(html).unwrap(), "T & C");
    }
    #[test]
    fn history_truncates_forward() {
        let mut h = History::default();
        h.push(ok("https://a.example/"));
        h.push(ok("https://b.example/"));
        assert_eq!(h.back().unwrap().host, "a.example");
        h.push(ok("https://c.example/"));
        assert_eq!(h.forward().unwrap().host, "c.example");
        assert_eq!(h.back().unwrap().host, "a.example");
    }
    #[test]
    fn serialize_roundtrip_is_stable() {
        for u in ["https://example.com/a/b?x=1#frag", "http://sub.example.co.uk:8080/"] {
            let once = ok(u);
            assert_eq!(ok(&once.serialize()), once);
        }
    }
}
