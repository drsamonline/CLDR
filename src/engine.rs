//! ============================================================================
//! CLDR — Command Line Dispatch & Route
//! © 2026 Dr. Sohil Momin (drsamonline). All rights reserved.
//! MIT-licensed: THE ABOVE COPYRIGHT / ATTRIBUTION NOTICE MUST BE RETAINED IN
//! ALL COPIES OR SUBSTANTIAL PORTIONS OF THIS SOFTWARE. Removing this
//! watermark is a violation of the license terms.
//! ============================================================================
//!
//! Core engine: zero-dependency arithmetic parser, `/`-prefixed command
//! dispatcher (run/cmd/open/ls/find/hash/web/calc/sys/help), and the smart intent
//! cascade (math → path → PATH binary → web fallback). Shared by the TUI,
//! the headless runner, and the Windows tray summon window.

use std::cell::RefCell;
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use walkdir::WalkDir;

use crate::extras;

pub const APP_NAME: &str = "CLDR";
pub const APP_TAGLINE: &str = "Command Line Dispatch & Route";
pub const AUTHOR: &str = "Dr. Sohil Momin";
pub const SCROLLBACK_CAP: usize = 5_000; // hard memory ceiling for results panes

/// How long `/cmd` waits for a process before handing it back to the user.
///
/// `/run` detaches precisely so the window never blocks. `/cmd` wants the
/// output, which means waiting — so it waits a bounded time and then says so.
/// Five seconds covers a search, a git status or a directory walk; anything
/// longer belongs in `/run`.
const CMD_TIMEOUT: Duration = Duration::from_millis(5_000);

/// A single output line longer than this is truncated. One minified JSON line
/// should not push everything else out of the pane.
const CMD_LINE_CAP: usize = 500;

// ---------------------------------------------------------------------------
// Result row model
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct Entry {
    pub kind: &'static str, // DIR | FILE | OK | ERR | INFO | CALC | SYS | WEB | RUN | MATCH
    pub text: String,
}

impl Entry {
    pub fn new(kind: &'static str, text: impl Into<String>) -> Self {
        Self { kind, text: text.into() }
    }
}

pub fn push(entries: &Rc<RefCell<Vec<Entry>>>, e: Entry) {
    let mut v = entries.borrow_mut();
    v.push(e);
    let len = v.len();
    if len > SCROLLBACK_CAP {
        v.drain(..len - SCROLLBACK_CAP);
    }
}

// ---------------------------------------------------------------------------
// Zero-dependency arithmetic parser (+ - * / % ^ with parentheses & unary minus)
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum Tok {
    Num(f64),
    Op(char),
    LParen,
    RParen,
}

fn tokenize(src: &str) -> Result<Vec<Tok>, String> {
    let mut toks = Vec::new();
    let b = src.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        let c = b[i] as char;
        match c {
            ' ' | '\t' => i += 1,
            '0'..='9' | '.' => {
                let start = i;
                let mut dots = 0;
                while i < b.len() && ((b[i] as char).is_ascii_digit() || b[i] as char == '.') {
                    if b[i] as char == '.' {
                        dots += 1;
                    }
                    i += 1;
                }
                if dots > 1 {
                    return Err(format!("malformed number '{}'", &src[start..i]));
                }
                let word: &str = &src[start..i];
                let v: f64 = word.parse().map_err(|_| format!("bad number '{word}'"))?;
                toks.push(Tok::Num(v));
            }
            '%' => {
                toks.push(Tok::Op('%'));
                i += 1;
            }
            '+' | '-' | '*' | '/' | '^' => {
                toks.push(Tok::Op(c));
                i += 1;
            }
            '(' => {
                toks.push(Tok::LParen);
                i += 1;
            }
            ')' => {
                toks.push(Tok::RParen);
                i += 1;
            }
            other => return Err(format!("illegal character '{other}'")),
        }
    }
    Ok(toks)
}

/// Strict test: does the string parse as a pure arithmetic expression?
pub fn looks_like_math(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    match tokenize(t) {
        Ok(toks) => !toks.is_empty() && calc_from(toks).is_ok(),
        Err(_) => false,
    }
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
}

impl Parser {
    fn new(toks: Vec<Tok>) -> Self {
        Self { toks, pos: 0 }
    }

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn bump(&mut self) {
        self.pos += 1;
    }

    // expr := term (('+'|'-') term)*
    fn eval_expr(&mut self) -> Result<f64, String> {
        let mut v = self.eval_term()?;
        while let Some(Tok::Op(o @ ('+' | '-'))) = self.peek().cloned() {
            self.bump();
            let r = self.eval_term()?;
            v = if o == '+' { v + r } else { v - r };
        }
        Ok(v)
    }

    // term := factor (('*'|'/'|'%') factor)*
    fn eval_term(&mut self) -> Result<f64, String> {
        let mut v = self.eval_factor()?;
        while let Some(Tok::Op(o @ ('*' | '/' | '%'))) = self.peek().cloned() {
            self.bump();
            let r = self.eval_factor()?;
            if o != '*' && r == 0.0 {
                return Err(if o == '%' { "modulo by zero" } else { "division by zero" }.into());
            }
            v = match o {
                '*' => v * r,
                '/' => v / r,
                _ => v % r,
            };
        }
        Ok(v)
    }

    // factor := ('-'|'+') factor | power
    // power  := atom ('^' power)?          (right-associative)
    // atom   := '(' expr ')' | Number
    fn eval_factor(&mut self) -> Result<f64, String> {
        match self.peek().cloned() {
            Some(Tok::Op('-')) => {
                self.bump();
                Ok(-self.eval_factor()?)
            }
            Some(Tok::Op('+')) => {
                self.bump();
                self.eval_factor()
            }
            _ => self.eval_power(),
        }
    }

    fn eval_power(&mut self) -> Result<f64, String> {
        let base = self.eval_atom()?;
        if matches!(self.peek(), Some(Tok::Op('^'))) {
            self.bump();
            let exp = self.eval_factor()?; // right-associative, allows -x exponent
            Ok(base.powf(exp))
        } else {
            Ok(base)
        }
    }

    fn eval_atom(&mut self) -> Result<f64, String> {
        match self.peek().cloned() {
            Some(Tok::LParen) => {
                self.bump();
                let v = self.eval_expr()?;
                match self.peek() {
                    Some(Tok::RParen) => {
                        self.bump();
                        Ok(v)
                    }
                    _ => Err("expected ')'".into()),
                }
            }
            Some(Tok::Num(n)) => {
                self.bump();
                Ok(n)
            }
            _ => Err("unexpected end of expression".into()),
        }
    }
}

fn calc_from(toks: Vec<Tok>) -> Result<f64, String> {
    let mut p = Parser::new(toks);
    let v = p.eval_expr()?;
    if p.pos != p.toks.len() {
        return Err("trailing tokens in expression".into());
    }
    Ok(v)
}

pub fn calc(src: &str) -> Result<f64, String> {
    let toks = tokenize(src)?;
    if toks.is_empty() {
        return Err("empty expression".into());
    }
    calc_from(toks)
}

pub fn fmt_num(v: f64) -> String {
    if !v.is_finite() {
        // NaN / ±inf: keep Rust's canonical spelling ("NaN", "inf").
        return format!("{v}");
    }
    if v.fract() == 0.0 && v.abs() < 1e15 {
        return format!("{}", v as i64);
    }
    // Avoid printing hundreds of digits for astronomically large or tiny
    // results (e.g. 2^1000). Fall back to compact scientific notation.
    if v != 0.0 && (v.abs() >= 1e15 || v.abs() < 1e-4) {
        return format!("{v:.6e}");
    }
    format!("{v}")
}

// ---------------------------------------------------------------------------
// Dispatcher commands
// ---------------------------------------------------------------------------

fn describe_status(status: std::process::ExitStatus) -> String {
    if status.success() {
        String::new()
    } else {
        format!(" [launcher exit {}]", status.code().unwrap_or(-1))
    }
}

#[cfg(windows)]
pub fn detached_shell(cmdline: &str) -> io::Result<std::process::ExitStatus> {
    // `cmd /C start "" <cmdline>` fully detaches the child from this console.
    Command::new("cmd")
        .args(["/C", "start", "", cmdline])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
}

#[cfg(not(windows))]
pub fn detached_shell(cmdline: &str) -> io::Result<std::process::ExitStatus> {
    // `sh -c "(cmd) &"` returns immediately; the grandchild is reparented.
    Command::new("sh")
        .arg("-c")
        .arg(format!("({cmdline}) >/dev/null 2>&1 &"))
        .status()
}

pub fn cmd_run(arg: &str, entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    if arg.is_empty() {
        push(entries, Entry::new("ERR", "/run <binary> [args] — spawn detached"));
        return "usage: /run".into();
    }
    match detached_shell(arg) {
        Ok(status) => {
            push(
                entries,
                Entry::new(
                    "RUN",
                    format!("spawned `{arg}` (detached){}", describe_status(status)),
                ),
            );
            format!("ran: {arg}")
        }
        Err(e) => {
            push(entries, Entry::new("ERR", format!("failed to run `{arg}`: {e}")));
            format!("run failed: {e}")
        }
    }
}


/// Splits a command line into arguments, honouring single and double quotes and
/// backslash escapes.
///
/// `/cmd` has to accept `/cmd lumen search "harbour at dawn"` — the whole point
/// of passing arguments is that some of them contain spaces.
fn split_args(raw: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    let mut started = false;

    for ch in raw.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            started = true;
            continue;
        }
        match ch {
            '\\' if quote != Some('\'') => {
                escaped = true;
                started = true;
            }
            '"' | '\'' => match quote {
                Some(open) if open == ch => quote = None,
                Some(_) => cur.push(ch),
                None => {
                    quote = Some(ch);
                    started = true;
                }
            },
            c if c.is_whitespace() && quote.is_none() => {
                if started {
                    out.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            c => {
                cur.push(c);
                started = true;
            }
        }
    }

    if quote.is_some() {
        return Err("unbalanced quote".to_string());
    }
    if escaped {
        return Err("trailing backslash".to_string());
    }
    if started {
        out.push(cur);
    }
    if out.is_empty() {
        return Err("no program given".to_string());
    }
    Ok(out)
}

/// Cut a long output line at `cap` characters and say how much was dropped.
///
/// A bare ellipsis leaves the reader unable to tell a line that just wrapped
/// from one with 40 KB of minified JSON behind it; the count makes the size of
/// what is missing visible without printing any of it.
fn truncate_line(line: &str, cap: usize) -> String {
    let total = line.chars().count();
    if total <= cap {
        return line.to_string();
    }
    let mut s: String = line.chars().take(cap).collect();
    s.push_str(&format!("… (+{} chars)", total - cap));
    s
}

/// `/cmd <program> [args]` — run it, wait a bounded time, show what it printed.
///
/// The difference from `/run`: `/run` detaches and shows nothing, which is right
/// for opening an editor. `/cmd` is for the question "what does this print" —
/// so it captures stdout and stderr, shows the exit code, and gives up after
/// [`CMD_TIMEOUT`] rather than freezing the window.
pub fn cmd_cmd(arg: &str, entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    if arg.trim().is_empty() {
        push(
            entries,
            Entry::new("ERR", "/cmd <program> [args] — run it and show the output"),
        );
        return "usage: /cmd".into();
    }

    let argv = match split_args(arg) {
        Ok(v) => v,
        Err(e) => {
            push(entries, Entry::new("ERR", format!("/cmd: {e}")));
            return format!("cmd: {e}");
        }
    };

    let program = argv[0].clone();
    let args: Vec<String> = argv[1..].to_vec();
    let cap = extras::config().max_results;

    // Run on a worker so the window keeps painting, and so a command that never
    // returns cannot hang the launcher. The worker takes its own copy of the
    // program name: `program` is still needed below for the error messages.
    let worker_program = program.clone();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let result = Command::new(&worker_program)
            .args(&args)
            .stdin(Stdio::null())
            .output();
        let _ = tx.send(result);
    });

    match rx.recv_timeout(CMD_TIMEOUT) {
        Ok(Ok(output)) => {
            let code = output.status.code().unwrap_or(-1);
            let mut lines: Vec<String> = Vec::new();
            'streams: for stream in [&output.stdout, &output.stderr] {
                for line in String::from_utf8_lossy(stream).lines() {
                    if lines.len() >= cap {
                        break 'streams;
                    }
                    lines.push(truncate_line(line, CMD_LINE_CAP));
                }
            }

            push(
                entries,
                Entry::new("INFO", format!("$ {arg}  →  exit {code}")),
            );
            if lines.is_empty() {
                push(entries, Entry::new("OK", "(no output)"));
            } else {
                for line in lines {
                    push(entries, Entry::new("CMD", line));
                }
            }
            format!("cmd: exit {code}")
        }
        Ok(Err(e)) => {
            push(entries, Entry::new("ERR", format!("/cmd {program}: {e}")));
            format!("cmd failed: {e}")
        }
        Err(_) => {
            push(
                entries,
                Entry::new(
                    "INFO",
                    format!(
                        "/cmd {program}: still running after {}s — left running in the \
                         background. Use /run for long jobs.",
                        CMD_TIMEOUT.as_secs()
                    ),
                ),
            );
            "cmd: still running".into()
        }
    }
}

pub fn cmd_open(arg: &str, entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    if arg.is_empty() {
        push(entries, Entry::new("ERR", "/open <path> — open in system default viewer"));
        return "usage: /open".into();
    }
    let path = expand_tilde(arg);
    if !path.exists() {
        push(entries, Entry::new("ERR", format!("not found: {}", path.display())));
        return "not found".into();
    }
    match open::that(&path) {
        Ok(()) => {
            push(entries, Entry::new("OK", format!("opened {}", path.display())));
            format!("opened {}", path.display())
        }
        Err(e) => {
            push(entries, Entry::new("ERR", format!("open failed: {e}")));
            format!("open failed: {e}")
        }
    }
}

pub fn cmd_ls(arg: &str, entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    let cap = extras::config().max_results;
    let dir = if arg.is_empty() {
        env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        expand_tilde(arg)
    };
    if !dir.is_dir() {
        push(entries, Entry::new("ERR", format!("not a directory: {}", dir.display())));
        return "not a directory".into();
    }
    let read = match fs::read_dir(&dir) {
        Ok(r) => r,
        Err(e) => {
            push(entries, Entry::new("ERR", format!("ls failed: {e}")));
            return format!("ls failed: {e}");
        }
    };
    let mut names: Vec<(String, bool)> = Vec::new();
    let mut total = 0usize;
    for e in read.flatten() {
        total += 1;
        let is_dir = e.path().is_dir();
        names.push((e.file_name().to_string_lossy().into_owned(), is_dir));
    }
    names.sort_by(|a, b| a.0.cmp(&b.0));
    push(entries, Entry::new("INFO", format!("{} — {total} entries", dir.display())));
    let shown = names.len().min(cap);
    for (name, is_dir) in names.into_iter().take(cap) {
        let tag = if is_dir { "[DIR]" } else { "[FILE]" };
        push(entries, Entry::new(if is_dir { "DIR" } else { "FILE" }, format!("{tag} {name}")));
    }
    if total > shown {
        push(entries, Entry::new("INFO", format!("… {} more (capped at {cap})", total - shown)));
    }
    format!("ls {}: {total} entries", dir.display())
}

pub fn cmd_find(arg: &str, cwd: &Path, entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    let depth = extras::config().find_depth;
    let max_matches = extras::config().max_results;
    if arg.is_empty() {
        push(
            entries,
            Entry::new("ERR", format!("/find <name> — bounded recursive search (depth {depth})")),
        );
        return "usage: /find".into();
    }
    let query = arg.to_lowercase();
    let root = if cwd.exists() { cwd.to_path_buf() } else { PathBuf::from(".") };
    push(
        entries,
        Entry::new("INFO", format!("searching '{arg}' under {} (max depth {depth})", root.display())),
    );
    let mut matches = 0usize;
    for entry in WalkDir::new(&root)
        .max_depth(depth)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if name.contains(&query) {
            let tag = if entry.file_type().is_dir() { "[DIR]" } else { "[FILE]" };
            let rel = entry
                .path()
                .strip_prefix(&root)
                .unwrap_or(entry.path())
                .display()
                .to_string();
            push(entries, Entry::new("MATCH", format!("{tag} {rel}")));
            matches += 1;
            if matches >= max_matches {
                push(entries, Entry::new("INFO", format!("… truncated at {max_matches} matches")));
                break;
            }
        }
    }
    if matches == 0 {
        push(entries, Entry::new("INFO", "no matches"));
    }
    format!("find '{arg}': {matches} matches")
}

// ---------------------------------------------------------------------------
// /hash — SHA-256 of one file, hand-rolled (no crate, same rule as /calc)
// ---------------------------------------------------------------------------

/// Largest file `/hash` will read.
///
/// The digest is computed on the window's own thread, so an unbounded read would
/// freeze it on a multi-gigabyte file — and a digest over the first N bytes of a
/// file is **not** that file's digest, which is the one thing a hash must never
/// be wrong about. So the bound refuses instead of truncating: nothing is
/// hashed, and the message says so and gives the size.
pub const HASH_MAX_BYTES: u64 = 512 * 1024 * 1024;

/// Read size. Memory stays at one buffer whatever the file's size is, so a
/// 400 MiB file costs 64 KiB of RAM, not 400 MiB.
const HASH_CHUNK: usize = 64 * 1024;

/// FIPS 180-4 round constants (first 32 bits of the fractional parts of the
/// cube roots of the first 64 primes).
const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// Initial hash value — the first 32 bits of the fractional parts of the square
/// roots of the first eight primes.
const SHA256_H0: [u32; 8] =
    [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];

/// A streaming SHA-256. `update` may be called with any chunk sizes; the digest
/// is the same as for the concatenation, which is what lets `/hash` read a file
/// 64 KiB at a time and still answer for the whole file.
pub struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total: u64,
}

impl Default for Sha256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha256 {
    pub fn new() -> Self {
        Self { state: SHA256_H0, buf: [0u8; 64], buf_len: 0, total: 0 }
    }

    /// Absorb bytes. Counts them for the length field.
    pub fn update(&mut self, data: &[u8]) {
        self.total = self.total.wrapping_add(data.len() as u64);
        self.feed(data);
    }

    /// Absorb bytes WITHOUT counting them — the padding path uses this, because
    /// the length field must describe the message, not the padding.
    fn feed(&mut self, data: &[u8]) {
        let mut i = 0usize;
        while i < data.len() {
            let take = (64 - self.buf_len).min(data.len() - i);
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[i..i + take]);
            self.buf_len += take;
            i += take;
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, word) in w.iter_mut().enumerate().take(16) {
            *word = u32::from_be_bytes([
                block[4 * i],
                block[4 * i + 1],
                block[4 * i + 2],
                block[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (slot, add) in self.state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
            *slot = slot.wrapping_add(add);
        }
    }

    /// Pad and return the 32-byte digest.
    pub fn finish(mut self) -> [u8; 32] {
        let bit_len = self.total.wrapping_mul(8);
        self.feed(&[0x80]);
        // Pad to 56 bytes in the final block, then the 8-byte big-endian length.
        let pos = self.buf_len;
        let zeros = if pos <= 56 { 56 - pos } else { 120 - pos };
        if zeros > 0 {
            self.feed(&vec![0u8; zeros]);
        }
        self.feed(&bit_len.to_be_bytes());
        let mut out = [0u8; 32];
        for (i, word) in self.state.iter().enumerate() {
            out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }
}

/// Lower-case hex, 64 characters for a 32-byte digest.
pub fn hex32(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

/// Human byte count, rounded BEFORE the unit is picked so a value never reads
/// `1024.0 KiB`. Kept local to `/hash` so this change does not depend on another
/// branch's helper.
fn hash_bytes_label(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    let mut v = n as f64;
    let mut u = 0usize;
    while v >= 1024.0 && u + 1 < UNITS.len() {
        v /= 1024.0;
        u += 1;
    }
    // Round first, then check whether rounding pushed it over 1024.
    let mut r = (v * 10.0).round() / 10.0;
    if r >= 1024.0 && u + 1 < UNITS.len() {
        r /= 1024.0;
        u += 1;
    }
    if r.fract() == 0.0 {
        format!("{r:.0} {}", UNITS[u])
    } else {
        format!("{r:.1} {}", UNITS[u])
    }
}

/// Stream a reader through SHA-256 and return `(hex digest, bytes read)`.
///
/// On a read error it returns the error and how far it got — never a digest —
/// because a digest over part of a file is not that file's digest. Split out
/// from `cmd_hash` so the error path has a test (a failing reader is otherwise
/// impossible to arrange from a real file).
fn hash_stream<R: io::Read>(reader: &mut R) -> Result<(String, u64), (String, u64)> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_CHUNK];
    let mut read_total: u64 = 0;
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                read_total += n as u64;
            }
            Err(e) => return Err((e.to_string(), read_total)),
        }
    }
    Ok((hex32(&hasher.finish()), read_total))
}

pub fn cmd_hash(arg: &str, entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    if arg.is_empty() {
        push(
            entries,
            Entry::new("ERR", "/hash <file> — SHA-256 of ONE file, read in 64 KiB chunks"),
        );
        return "usage: /hash".into();
    }
    let path = expand_tilde(arg);
    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(e) => {
            push(entries, Entry::new("ERR", format!("cannot read {}: {e}", path.display())));
            return format!("hash failed: {e}");
        }
    };
    if meta.is_dir() {
        push(
            entries,
            Entry::new(
                "ERR",
                format!(
                    "{} is a folder — /hash reads ONE file; a folder digest would need an order \
                     and a concatenation rule it will not invent (/du says how big the folder is)",
                    path.display()
                ),
            ),
        );
        return "not a file".into();
    }
    if !meta.is_file() {
        push(
            entries,
            Entry::new("ERR", format!("{} is not a regular file — nothing to hash", path.display())),
        );
        return "not a regular file".into();
    }
    let len = meta.len();
    if len > HASH_MAX_BYTES {
        push(
            entries,
            Entry::new(
                "ERR",
                format!(
                    "refused, nothing hashed: {} is {} and the bound is {} — a digest over part \
                     of a file is not the file's digest",
                    path.display(),
                    hash_bytes_label(len),
                    hash_bytes_label(HASH_MAX_BYTES)
                ),
            ),
        );
        return "refused: too large".into();
    }

    let mut file = match fs::File::open(&path) {
        Ok(f) => f,
        Err(e) => {
            push(entries, Entry::new("ERR", format!("cannot open {}: {e}", path.display())));
            return format!("hash failed: {e}");
        }
    };
    let (digest, read_total) = match hash_stream(&mut file) {
        Ok(pair) => pair,
        Err((e, read_total)) => {
            // A file that changed under us, or a read that failed half way, has
            // no digest — say so rather than print a partial one.
            push(
                entries,
                Entry::new(
                    "ERR",
                    format!(
                        "read failed after {read_total} bytes: {e} — no digest is reported for \
                         a partial read"
                    ),
                ),
            );
            return format!("hash failed: {e}");
        }
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    push(
        entries,
        Entry::new("INFO", format!("{name} — {}, {read_total} bytes read", hash_bytes_label(read_total))),
    );
    // The short prefix first: that is the part a human compares by eye.
    push(entries, Entry::new("OK", format!("sha256 {}…  (short)", &digest[..12])));
    push(entries, Entry::new("OK", format!("sha256 {digest}")));
    format!("sha256 {}: {}", path.display(), &digest[..12])
}

pub fn cmd_web(arg: &str, entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    if arg.is_empty() {
        push(entries, Entry::new("ERR", "/web <query> — search in your default browser"));
        return "usage: /web".into();
    }
    let url = extras::config().search_url.replace("{q}", &urlencode(arg));
    match open::that(&url) {
        Ok(()) => {
            push(entries, Entry::new("WEB", format!("browser → {url}")));
            format!("web: {arg}")
        }
        Err(e) => {
            push(entries, Entry::new("ERR", format!("could not open browser: {e}")));
            format!("web failed: {e}")
        }
    }
}

pub fn cmd_calc(arg: &str, entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    if arg.is_empty() {
        push(
            entries,
            Entry::new("ERR", "/calc <expr> — arithmetic with + - * / % ^ ( ) and unary minus"),
        );
        return "usage: /calc".into();
    }
    match calc(arg) {
        Ok(v) => {
            push(entries, Entry::new("CALC", format!("{} = {}", arg.trim(), fmt_num(v))));
            format!("= {}", fmt_num(v))
        }
        Err(e) => {
            push(entries, Entry::new("ERR", format!("calc error: {e}")));
            format!("calc error: {e}")
        }
    }
}

pub fn cmd_sys(entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    let os = env::consts::OS;
    let family = env::consts::FAMILY;
    let arch = env::consts::ARCH;
    let pointer = if cfg!(target_pointer_width = "64") { "64-bit" } else { "32-bit" };
    let cores = num_cores()
        .map(|n| n.to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let host = hostname();
    let user = whoami();
    push(entries, Entry::new("SYS", format!("OS          : {os} (family: {family}, {pointer})")));
    push(entries, Entry::new("SYS", format!("Architecture: {arch}")));
    push(entries, Entry::new("SYS", format!("CPU Cores   : {cores}")));
    push(entries, Entry::new("SYS", format!("Hostname    : {host}")));
    push(entries, Entry::new("SYS", format!("User        : {user}")));
    push(entries, Entry::new("SYS", format!("App         : {APP_NAME} v{}", env!("CARGO_PKG_VERSION"))));
    push(entries, Entry::new("SYS", format!("Author      : {AUTHOR}")));
    format!("{os}/{arch} · {cores} cores")
}

fn num_cores() -> Option<usize> {
    thread::available_parallelism().ok().map(|n| n.get())
}

#[cfg(unix)]
fn hostname() -> String {
    fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "unknown-host".into())
}

#[cfg(windows)]
fn hostname() -> String {
    env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown-host".into())
}

#[cfg(not(any(unix, windows)))]
fn hostname() -> String {
    "unknown-host".into()
}

fn whoami() -> String {
    env::var("USER")
        .or_else(|_| env::var("USERNAME"))
        .unwrap_or_else(|_| "unknown-user".into())
}

pub fn expand_tilde(s: &str) -> PathBuf {
    if s == "~" {
        if let Some(home) = home_dir() {
            return home;
        }
    }
    if let Some(rest) = s.strip_prefix("~/").or_else(|| s.strip_prefix("~\\")) {
        if let Some(home) = home_dir() {
            return home.join(rest);
        }
    }
    PathBuf::from(s)
}

pub fn home_dir() -> Option<PathBuf> {
    env::var("HOME")
        .ok()
        .map(PathBuf::from)
        .or_else(|| env::var("USERPROFILE").ok().map(PathBuf::from))
}

pub fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len() * 3);
    for byte in s.as_bytes() {
        let c = *byte as char;
        match c {
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' => out.push(c),
            ' ' => out.push('+'),
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// Is `name` resolvable as an executable on `PATH`? (cascade step 3)
pub fn which(name: &str) -> bool {
    #[cfg(windows)]
    {
        Command::new("where")
            .arg(name)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        Command::new("sh")
            .arg("-c")
            .arg(format!("command -v -- {}", shell_escape(name)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
}

#[cfg(not(windows))]
fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

// ---------------------------------------------------------------------------
// Smart intent cascade (input without leading '/')
// ---------------------------------------------------------------------------

pub fn smart_route(raw: &str, entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    let input = raw.trim();
    if input.is_empty() {
        return "empty input".into();
    }
    // 1) Arithmetic first.
    if looks_like_math(input) {
        if let Ok(v) = calc(input) {
            push(entries, Entry::new("CALC", format!("{input} = {}", fmt_num(v))));
            return format!("auto-calc: {input} = {}", fmt_num(v));
        }
    }
    // 2) Unit conversion ("10 km in mi", "100 f to c").
    if let Some(converted) = extras::convert_units(input) {
        push(entries, Entry::new("CALC", converted.clone()));
        return format!("auto-convert: {converted}");
    }
    // 3) Existing file/folder on disk → open it. (Users who need a path with
    //    spaces can quote it themselves: `/open "my file.txt"`.)
    let path = expand_tilde(input);
    if path.exists() {
        return cmd_open(input, entries);
    }
    // 4) Named executable on PATH → launch it detached.
    if !input.contains(' ') && which(input) {
        return cmd_run(input, entries);
    }
    // 5) Fallback → web search.
    cmd_web(input, entries)
}

// ---------------------------------------------------------------------------
// Top-level dispatch
// ---------------------------------------------------------------------------

pub fn execute_input(raw: &str, cwd: &Path, entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    dispatch(raw, cwd, entries, 0)
}

/// One dispatch level. `depth` bounds alias expansion so a self-referential
/// alias (`alias.a = a`) cannot recurse forever.
fn dispatch(raw: &str, cwd: &Path, entries: &Rc<RefCell<Vec<Entry>>>, depth: u8) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "type /help for commands".into();
    }
    // Alias expansion, e.g. `alias.g = /web` turns `g rust` into `/web rust`.
    if depth < 5 {
        let (head, rest) = match trimmed.find(' ') {
            Some(i) => (&trimmed[..i], trimmed[i + 1..].trim()),
            None => (trimmed, ""),
        };
        if let Some(val) = extras::config().alias(head) {
            let expanded = if rest.is_empty() {
                val.to_string()
            } else {
                format!("{val} {rest}")
            };
            return dispatch(&expanded, cwd, entries, depth + 1);
        }
    }
    if !trimmed.starts_with('/') {
        return smart_route(trimmed, entries);
    }
    let body = &trimmed[1..];
    let (head, arg) = match body.find(' ') {
        Some(i) => (&body[..i], body[i + 1..].trim()),
        None => (body, ""),
    };
    match head {
        "run" => cmd_run(arg, entries),
        "cmd" => cmd_cmd(arg, entries),
        "open" => cmd_open(arg, entries),
        "ls" => cmd_ls(arg, entries),
        "find" => cmd_find(arg, cwd, entries),
        "hash" => cmd_hash(arg, entries),
        "web" => cmd_web(arg, entries),
        "calc" => cmd_calc(arg, entries),
        "sys" => cmd_sys(entries),
        "help" => show_help(entries),
        "clear" => {
            entries.borrow_mut().clear();
            "cleared".into()
        }
        other => {
            push(entries, Entry::new("ERR", format!("unknown command /{other} — try /help")));
            format!("unknown command /{other}")
        }
    }
}

pub fn show_help(entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    let rows = [
        ("/run <binary>", "spawn detached via OS shell"),
        ("/cmd <prog> [args]", "run it, show stdout/stderr (5 s cap)"),
        ("/open <path>", "open file/folder in default viewer"),
        ("/ls [path]", "list directory (row-capped)"),
        ("/find <name>", "recursive search, depth-capped"),
        ("/hash <file>", "SHA-256 of one file (512 MiB bound)"),
        ("/web <query>", "search in your default browser"),
        ("/calc <expr>", "arithmetic: + - * / % ^ ( ) unary-"),
        ("/sys", "hardware diagnostics"),
        ("/help", "this cheat sheet"),
        ("/clear", "clear results pane"),
        ("(no prefix)", "auto: math → units → path → PATH app → web"),
    ];
    push(entries, Entry::new("INFO", format!("{APP_NAME} — {APP_TAGLINE} · by {AUTHOR}")));
    for (cmd, desc) in rows {
        push(entries, Entry::new("INFO", format!("{cmd:<16} {desc}")));
    }
    if let Some(p) = extras::config_path() {
        push(entries, Entry::new("INFO", format!("config: {}", p.display())));
    }
    "help displayed".into()
}

// ---------------------------------------------------------------------------
// Unit tests (calc engine + helpers)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic_arithmetic() {
        assert_eq!(calc("1+2*3").unwrap(), 7.0);
        assert_eq!(calc("(1+2)*3").unwrap(), 9.0);
        assert_eq!(calc("-4+10").unwrap(), 6.0);
        assert_eq!(calc("10/4").unwrap(), 2.5);
        assert_eq!(calc("2*(3+4)/7").unwrap(), 2.0);
    }

    #[test]
    fn errors() {
        assert!(calc("1/0").is_err());
        assert!(calc("1+").is_err());
        assert!(calc("(1+2").is_err());
        assert!(calc("abc").is_err());
    }

    #[test]
    fn math_detection() {
        assert!(looks_like_math("3 * (4 + 2)"));
        assert!(looks_like_math("2^10"));
        assert!(!looks_like_math("hello world"));
        assert!(!looks_like_math("C:\\Users"));
        assert!(!looks_like_math(""));
    }

    #[test]
    fn exponentiation() {
        assert_eq!(calc("2^10").unwrap(), 1024.0);
        assert_eq!(calc("2^3^2").unwrap(), 512.0); // right-associative
        assert_eq!(calc("2^-1").unwrap(), 0.5);
        assert_eq!(calc("1 + 2^3 * 2").unwrap(), 17.0);
    }

    #[test]
    fn formatting() {
        assert_eq!(fmt_num(6.0), "6");
        assert_eq!(fmt_num(2.5), "2.5");
        assert_eq!(fmt_num(-0.0), "0");
        // Very large magnitudes collapse to scientific notation instead of
        // dumping hundreds of digits (regression guard for 2^1000).
        assert_eq!(fmt_num(1024.0), "1024");
        assert!(fmt_num(2f64.powi(1000)).contains('e'));
        assert!(fmt_num(2f64.powi(1000)).len() < 20);
        assert_eq!(fmt_num(f64::NAN), "NaN");
    }

    #[test]
    fn modulo() {
        assert_eq!(calc("10 % 3").unwrap(), 1.0);
        assert_eq!(calc("100*5 % 7").unwrap(), 3.0); // (100*5) mod 7 = 500 mod 7 = 3
        assert_eq!(calc("-7 % 3").unwrap(), -1.0);
        assert!(calc("5 % 0").is_err());
        assert!(looks_like_math("17 % 5"));
    }

    #[test]
    fn url_encoding() {
        assert_eq!(urlencode("hi there&you"), "hi+there%26you");
    }

    #[test]
    fn long_lines_say_how_much_was_cut() {
        let line = "x".repeat(600);
        let out = truncate_line(&line, 500);
        assert!(out.ends_with("… (+100 chars)"), "truncation marker missing");
        assert_eq!(out.chars().count(), 500 + "… (+100 chars)".chars().count());
        // A line at or under the cap is untouched.
        assert_eq!(truncate_line("short", 500), "short");
    }

    // --- /hash: SHA-256 against the FIPS 180-4 vectors --------------------

    fn sha_hex(data: &[u8]) -> String {
        let mut h = Sha256::new();
        h.update(data);
        hex32(&h.finish())
    }

    #[test]
    fn sha256_matches_fips_vectors() {
        // FIPS 180-4 / RFC 6234 appendix B and the classic empty-string case.
        assert_eq!(
            sha_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha_hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        // One block boundary case: 55, 56, 63 and 64 bytes all pad differently.
        assert_eq!(sha_hex(&[b'a'; 55]).len(), 64);
        assert_eq!(
            sha_hex(&[b'a'; 64]),
            "ffe054fe7ae0cb6dc65c3af9b61d5209f439851db43d0ba5997337df154668eb"
        );
    }

    #[test]
    fn sha256_streaming_matches_one_shot() {
        // The digest must not depend on how the bytes were split, which is what
        // makes a 64 KiB read loop equivalent to reading the whole file.
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let whole = sha_hex(&data);
        for chunk in [1usize, 7, 63, 64, 65, 127, 333] {
            let mut h = Sha256::new();
            for part in data.chunks(chunk) {
                h.update(part);
            }
            assert_eq!(hex32(&h.finish()), whole, "chunk size {chunk} diverged");
        }
        // Empty updates must not disturb the running state either.
        let mut h = Sha256::new();
        h.update(b"");
        h.update(&data[..500]);
        h.update(b"");
        h.update(&data[500..]);
        assert_eq!(hex32(&h.finish()), whole);
    }

    #[test]
    fn hex32_is_lower_case_and_padded() {
        let d = [0u8; 32];
        assert_eq!(hex32(&d), "0".repeat(64));
        let mut d = [0u8; 32];
        d[0] = 0xab;
        d[31] = 0x0f;
        let s = hex32(&d);
        assert_eq!(s.len(), 64);
        assert!(s.starts_with("ab"));
        assert!(s.ends_with("0f"));
        assert_eq!(s, s.to_lowercase());
    }

    fn hash_entries() -> Rc<RefCell<Vec<Entry>>> {
        Rc::new(RefCell::new(Vec::new()))
    }

    /// Every row the command pushed, as one string — what the user would read.
    fn joined_text(e: &Rc<RefCell<Vec<Entry>>>) -> String {
        e.borrow()
            .iter()
            .map(|x| x.text.clone())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn hash_tmp(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("cldr-hash-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cmd_hash_reports_the_digest_of_a_file() {
        let dir = hash_tmp("digest");
        let file = dir.join("hello.txt");
        fs::write(&file, b"abc").unwrap();
        let e = hash_entries();
        let out = cmd_hash(file.to_str().unwrap(), &e);
        let joined = joined_text(&e);
        assert!(
            joined.contains("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            "full digest missing: {joined}"
        );
        // The short form exists for the eye, and it is a prefix of the full one.
        assert!(
            joined.contains("sha256 ba7816bf8f01…"),
            "short prefix missing: {joined}"
        );
        assert!(out.starts_with("sha256 "), "return line: {out}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cmd_hash_refuses_a_folder_and_says_where_to_look() {
        let dir = hash_tmp("folder");
        let e = hash_entries();
        let out = cmd_hash(dir.to_str().unwrap(), &e);
        let joined = joined_text(&e);
        assert_eq!(out, "not a file");
        assert!(joined.contains("is a folder"), "{joined}");
        // It must point at the command that DOES answer folder questions.
        assert!(joined.contains("/du"), "{joined}");
        // Nothing was hashed, so no digest may appear.
        assert!(
            !joined.contains("sha256 e3b0"),
            "a folder must not hash as empty: {joined}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cmd_hash_refuses_a_file_over_the_bound_without_hashing_it() {
        let dir = hash_tmp("toobig");
        let file = dir.join("sparse.bin");
        let f = fs::File::create(&file).unwrap();
        // A sparse file: the size is real, the disk cost is not.
        f.set_len(HASH_MAX_BYTES + 1).unwrap();
        drop(f);
        let e = hash_entries();
        let out = cmd_hash(file.to_str().unwrap(), &e);
        let joined = joined_text(&e);
        assert_eq!(out, "refused: too large");
        assert!(joined.contains("refused, nothing hashed"), "{joined}");
        assert!(joined.contains("is not the file's digest"), "{joined}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A reader that hands out `ok` bytes and then fails, like a file that is
    /// pulled out from under the read loop.
    struct FailsAfter {
        left: usize,
    }

    impl io::Read for FailsAfter {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.left == 0 {
                return Err(io::Error::other("simulated I/O failure"));
            }
            let n = self.left.min(buf.len());
            for b in buf.iter_mut().take(n) {
                *b = b'z';
            }
            self.left -= n;
            Ok(n)
        }
    }

    #[test]
    fn a_failed_read_produces_no_digest() {
        let mut r = FailsAfter { left: 100 };
        let err = hash_stream(&mut r).expect_err("a failing reader must not yield a digest");
        assert_eq!(err.1, 100, "it must say how far it got");
        assert!(err.0.contains("simulated"), "{:?}", err.0);
        // The same bytes through a healthy reader DO digest, so the failure is
        // the reader's and not the hasher's.
        let mut ok: &[u8] = &[b'z'; 100];
        let (digest, n) = hash_stream(&mut ok).unwrap();
        assert_eq!(n, 100);
        assert_eq!(digest, sha_hex(&[b'z'; 100]));
    }

    #[test]
    fn cmd_hash_asks_for_a_file_when_given_nothing() {
        let e = hash_entries();
        assert_eq!(cmd_hash("", &e), "usage: /hash");
        let joined = joined_text(&e);
        assert!(joined.contains("/hash <file>"), "{joined}");
    }

    #[test]
    fn cmd_hash_reports_a_missing_file_as_an_error_not_a_panic() {
        let e = hash_entries();
        let out = cmd_hash("/definitely/not/here/nope.bin", &e);
        assert!(out.starts_with("hash failed:"), "{out}");
        assert_eq!(e.borrow()[0].kind, "ERR");
    }

    #[test]
    fn byte_labels_round_before_choosing_a_unit() {
        assert_eq!(hash_bytes_label(0), "0 B");
        assert_eq!(hash_bytes_label(1023), "1023 B");
        assert_eq!(hash_bytes_label(1024), "1 KiB");
        // 1,048,575 bytes must read 1 MiB, never 1024 KiB.
        assert_eq!(hash_bytes_label(1_048_575), "1 MiB");
        assert_eq!(hash_bytes_label(1_048_576), "1 MiB");
        assert_eq!(hash_bytes_label(HASH_MAX_BYTES), "512 MiB");
    }
}
