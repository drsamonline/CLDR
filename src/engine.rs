//! ============================================================================
//! CLDR — Command Line Dispatch & Route
//! © 2026 Dr. Sohil Momin (drsamonline). All rights reserved.
//! MIT-licensed: THE ABOVE COPYRIGHT / ATTRIBUTION NOTICE MUST BE RETAINED IN
//! ALL COPIES OR SUBSTANTIAL PORTIONS OF THIS SOFTWARE. Removing this
//! watermark is a violation of the license terms.
//! ============================================================================
//!
//! Core engine: zero-dependency arithmetic parser, `/`-prefixed command
//! dispatcher (run/cmd/open/ls/find/web/calc/sys/help), and the smart intent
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

/// How many of the biggest files `/du` names. The total is the answer; the list is
/// what makes a total actionable.
const DU_TOP: usize = 5;

/// A byte count a person can read. Binary units, because the number being reported
/// is a disk's, and one decimal is enough to tell 1.5 MiB from 1.6 MiB.
fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = n as f64;
    let mut i = 0usize;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    // 1_048_575 bytes is 1024.0 KiB at one decimal, which reads as a unit that does
    // not exist yet. Round first, then let the rounding promote the unit.
    if i > 0 && i < UNITS.len() - 1 && (v * 10.0).round() / 10.0 >= 1024.0 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// The `s` a count needs, so a one-item folder does not read as "1 folders".
fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// `/du [path]` — how much a folder weighs.
///
/// `/ls` says what is in a folder and `/find` says where a name is; neither said how
/// big anything is, which is the question a launcher gets when a disk fills up. The
/// walk is bounded the same way `/find` is (`find_depth`) and it **says** when that
/// bound left something out, because a total that silently skipped half a tree is
/// worse than no total. Links are not followed (a link loop would otherwise be
/// unbounded), and an entry whose metadata cannot be read is counted rather than
/// fatal — the answer is then honest about being incomplete.
pub fn cmd_du(arg: &str, entries: &Rc<RefCell<Vec<Entry>>>) -> String {
    let depth = extras::config().find_depth;
    let root = if arg.is_empty() {
        env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
    } else {
        expand_tilde(arg)
    };
    if !root.is_dir() {
        push(
            entries,
            Entry::new("ERR", format!("/du <path> — not a directory: {}", root.display())),
        );
        return "not a directory".into();
    }
    push(
        entries,
        Entry::new(
            "INFO",
            format!("{} — sizes below (max depth {depth}, links not followed)", root.display()),
        ),
    );
    let mut bytes = 0u64;
    let mut files = 0usize;
    let mut dirs = 0usize;
    let mut links = 0usize;
    let mut unreadable = 0usize;
    let mut at_cap = 0usize;
    let mut biggest: Vec<(u64, PathBuf)> = Vec::new();
    for entry in WalkDir::new(&root).max_depth(depth).follow_links(false).into_iter() {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => {
                unreadable += 1;
                continue;
            }
        };
        let ft = entry.file_type();
        if ft.is_symlink() {
            links += 1;
            continue;
        }
        if ft.is_dir() {
            // The root is the folder being measured, not one of the folders in it.
            if entry.depth() == 0 {
                continue;
            }
            dirs += 1;
            // A directory sitting at the depth cap was never entered, so whatever is
            // inside it is missing from the total — and the summary has to say so.
            if entry.depth() >= depth {
                at_cap += 1;
            }
            continue;
        }
        let len = match entry.metadata() {
            Ok(m) => m.len(),
            Err(_) => {
                unreadable += 1;
                0
            }
        };
        bytes += len;
        files += 1;
        biggest.push((len, entry.path().to_path_buf()));
    }
    biggest.sort_by(|a, b| b.0.cmp(&a.0));
    for (len, path) in biggest.iter().take(DU_TOP) {
        let rel = path.strip_prefix(&root).unwrap_or(path).display().to_string();
        push(entries, Entry::new("FILE", format!("{:>9}  {rel}", human_bytes(*len))));
    }
    let mut summary = format!(
        "{} — {files} file{}, {dirs} folder{}",
        human_bytes(bytes),
        plural(files),
        plural(dirs)
    );
    if links > 0 {
        summary += &format!(", {links} links not followed");
    }
    if unreadable > 0 {
        summary += &format!(", {unreadable} unreadable");
    }
    push(entries, Entry::new("OK", summary.clone()));
    if at_cap > 0 {
        push(
            entries,
            Entry::new(
                "INFO",
                format!("… {at_cap} folders at depth {depth} were not entered — the total excludes them"),
            ),
        );
    }
    format!("du {}: {summary}", root.display())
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
        "du" => cmd_du(arg, entries),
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
        ("/du [path]", "how big a folder is, depth-capped"),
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

    // -- /du -------------------------------------------------------------

    fn scratch_tree(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static N: AtomicUsize = AtomicUsize::new(0);
        let n = N.fetch_add(1, Ordering::SeqCst);
        let p = env::temp_dir().join(format!("cldr-du-{}-{tag}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn written(path: &Path, bytes: usize) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, vec![b'x'; bytes]).unwrap();
    }

    fn du_text(dir: &Path) -> (String, Vec<String>) {
        let entries = Rc::new(RefCell::new(Vec::new()));
        let out = cmd_du(&dir.display().to_string(), &entries);
        let rows = entries.borrow().iter().map(|e| format!("{} {}", e.kind, e.text)).collect();
        (out, rows)
    }

    #[test]
    fn human_bytes_steps_and_promotes() {
        assert_eq!(human_bytes(0), "0 B");
        assert_eq!(human_bytes(1023), "1023 B");
        assert_eq!(human_bytes(1024), "1.0 KiB");
        assert_eq!(human_bytes(1536), "1.5 KiB");
        assert_eq!(human_bytes(1024 * 1024), "1.0 MiB");
        // Rounds to 1024.0 KiB, which must be said as 1.0 MiB and not as a unit that
        // does not exist.
        assert_eq!(human_bytes(1_048_575), "1.0 MiB");
        assert_eq!(human_bytes(1024 * 1024 * 1024), "1.0 GiB");
    }

    #[test]
    fn du_totals_a_nested_tree() {
        let root = scratch_tree("nested");
        written(&root.join("a.txt"), 10);
        written(&root.join("b.txt"), 20);
        written(&root.join("sub/deeper/c.txt"), 30);
        let (out, rows) = du_text(&root);
        assert!(out.contains("60 B"), "total missing from {out}");
        assert!(out.contains("3 files"), "file count missing from {out}");
        assert!(out.contains("2 folders"), "folder count missing from {out}");
        // The biggest file is named, and it is the 30-byte one.
        assert!(rows.iter().any(|r| r.contains("30 B") && r.contains("c.txt")), "{rows:?}");
        // Nothing was left out, so nothing claims to have been.
        assert!(!rows.iter().any(|r| r.contains("not entered")), "{rows:?}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn du_says_what_the_depth_cap_hides() {
        let root = scratch_tree("cap");
        let depth = extras::config().find_depth;
        // One file inside the cap, one below it.
        written(&root.join("seen.txt"), 7);
        let mut deep = root.clone();
        for i in 0..depth {
            deep = deep.join(format!("d{i}"));
        }
        written(&deep.join("unseen.txt"), 5_000);
        let (out, rows) = du_text(&root);
        assert!(out.contains("7 B"), "the file inside the cap must be counted: {out}");
        assert!(!out.contains("5.0 KiB"), "a file past the cap must not be counted: {out}");
        assert!(
            rows.iter().any(|r| r.contains("were not entered")),
            "the cap must be reported, not silent: {rows:?}"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn du_pluralises_a_single_file() {
        let root = scratch_tree("one");
        written(&root.join("only.txt"), 3);
        let (out, _rows) = du_text(&root);
        assert!(out.contains("1 file,"), "{out}");
        assert!(out.contains("0 folders"), "{out}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn du_refuses_something_that_is_not_a_directory() {
        let root = scratch_tree("notadir");
        let file = root.join("plain.txt");
        written(&file, 1);
        let entries = Rc::new(RefCell::new(Vec::new()));
        let out = cmd_du(&file.display().to_string(), &entries);
        assert_eq!(out, "not a directory");
        assert!(entries.borrow()[0].text.contains("not a directory"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn du_does_not_follow_a_link() {
        let root = scratch_tree("link");
        written(&root.join("real.txt"), 12);
        let outside = scratch_tree("outside");
        written(&outside.join("heavy.txt"), 4_096);
        std::os::unix::fs::symlink(&outside, root.join("linked")).unwrap();
        let (out, _rows) = du_text(&root);
        assert!(out.contains("12 B"), "{out}");
        assert!(!out.contains("4.0 KiB"), "the link's target must not be walked: {out}");
        assert!(out.contains("1 links not followed"), "{out}");
        fs::remove_dir_all(&root).unwrap();
        fs::remove_dir_all(&outside).unwrap();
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
}
