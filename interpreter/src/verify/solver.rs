//! A long-lived SMT solver process spoken to in SMT-LIB2 text
//! (`design-docs/SMT.md` §3).
//!
//! The solver is never linked: z3 (or any solver that reads SMT-LIB2
//! on stdin) runs as a child process, and queries are bracketed with
//! `push` / `pop` so one process serves the whole run. Determinism
//! comes from a fixed random seed and an `rlimit` (a step budget, not
//! a wall-clock timeout), so the same query gets the same answer on a
//! loaded machine.

use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

/// Steps the solver may spend on one `check-sat` before answering
/// `unknown`. z3's `rlimit` counts internal work, so the verdict does
/// not depend on how busy the machine is.
pub const DEFAULT_RLIMIT: u64 = 5_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SatResult {
    Sat,
    Unsat,
    Unknown,
}

pub struct Solver {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    /// Every line sent, kept so `TOY_SMT_DEBUG=1` can show the query
    /// that produced a surprising answer.
    log: Option<Vec<String>>,
}

/// Where the solver binary is: `TOY_SMT_SOLVER`, else `z3` on `PATH`.
pub fn locate() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("TOY_SMT_SOLVER") {
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join("z3"))
        .find(|candidate| candidate.is_file())
}

/// The solver's own version line (`Z3 version 4.x - 64 bit`), for
/// `toy version` and for error messages.
pub fn version(path: &PathBuf) -> Option<String> {
    let out = Command::new(path).arg("--version").output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().next().map(|l| l.trim().to_string())
}

impl Solver {
    pub fn spawn(path: &PathBuf, rlimit: u64) -> Result<Self, String> {
        let mut child = Command::new(path)
            .args(["-in", "-smt2"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("cannot start SMT solver `{}`: {e}", path.display()))?;
        let stdin = child.stdin.take().ok_or("solver stdin unavailable")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("solver stdout unavailable")?);
        let log = std::env::var("TOY_SMT_DEBUG").ok().filter(|v| v == "1").map(|_| Vec::new());
        let mut solver = Solver { child, stdin, stdout, log };
        solver.send("(set-option :produce-models true)")?;
        solver.send("(set-option :smt.random_seed 0)")?;
        solver.send("(set-option :sat.random_seed 0)")?;
        solver.send(&format!("(set-option :rlimit {rlimit})"))?;
        Ok(solver)
    }

    /// Send one command that produces no output.
    pub fn send(&mut self, line: &str) -> Result<(), String> {
        if let Some(log) = &mut self.log {
            log.push(line.to_string());
        }
        writeln!(self.stdin, "{line}").map_err(|e| format!("SMT solver write failed: {e}"))
    }

    pub fn push(&mut self) -> Result<(), String> {
        self.send("(push 1)")
    }

    pub fn pop(&mut self) -> Result<(), String> {
        self.send("(pop 1)")
    }

    pub fn check_sat(&mut self) -> Result<SatResult, String> {
        self.send("(check-sat)")?;
        self.stdin.flush().map_err(|e| format!("SMT solver write failed: {e}"))?;
        let answer = self.read_sexpr()?;
        match answer.trim() {
            "sat" => Ok(SatResult::Sat),
            "unsat" => Ok(SatResult::Unsat),
            "unknown" => Ok(SatResult::Unknown),
            other => Err(format!("unexpected SMT solver answer: {other}")),
        }
    }

    /// Values of `names` in the model of the last `sat`, as the raw
    /// SMT-LIB literals (`#x00000000000000ff`, `true`).
    pub fn get_values(&mut self, names: &[String]) -> Result<Vec<(String, String)>, String> {
        if names.is_empty() {
            return Ok(Vec::new());
        }
        self.send(&format!("(get-value ({}))", names.join(" ")))?;
        self.stdin.flush().map_err(|e| format!("SMT solver write failed: {e}"))?;
        let text = self.read_sexpr()?;
        parse_value_list(&text)
    }

    /// The commands sent so far, when `TOY_SMT_DEBUG=1`.
    pub fn transcript(&self) -> Option<String> {
        self.log.as_ref().map(|l| l.join("\n"))
    }

    /// Read one complete answer: an atom on one line, or a
    /// parenthesised form that may span lines.
    fn read_sexpr(&mut self) -> Result<String, String> {
        let mut out = String::new();
        let mut depth: i64 = 0;
        loop {
            let mut line = String::new();
            let n = self
                .stdout
                .read_line(&mut line)
                .map_err(|e| format!("SMT solver read failed: {e}"))?;
            if n == 0 {
                return Err("SMT solver exited unexpectedly".to_string());
            }
            if out.is_empty() && line.trim().is_empty() {
                continue;
            }
            // Solver errors arrive as `(error "...")`; surface them.
            for c in line.chars() {
                match c {
                    '(' => depth += 1,
                    ')' => depth -= 1,
                    _ => {}
                }
            }
            out.push_str(&line);
            if depth <= 0 {
                break;
            }
        }
        if out.trim_start().starts_with("(error") {
            return Err(format!("SMT solver error: {}", out.trim()));
        }
        Ok(out)
    }
}

impl Drop for Solver {
    fn drop(&mut self) {
        let _ = writeln!(self.stdin, "(exit)");
        let _ = self.stdin.flush();
        let _ = self.child.wait();
    }
}

/// `((a #x01) (b true))` → `[("a", "#x01"), ("b", "true")]`.
fn parse_value_list(text: &str) -> Result<Vec<(String, String)>, String> {
    let tokens = tokenize(text);
    let mut out = Vec::new();
    let mut i = 0;
    // Skip the outer `(`.
    if tokens.first().map(String::as_str) != Some("(") {
        return Err(format!("unexpected get-value answer: {text}"));
    }
    i += 1;
    while i < tokens.len() && tokens[i] != ")" {
        if tokens[i] != "(" {
            return Err(format!("unexpected get-value answer: {text}"));
        }
        let name = tokens.get(i + 1).cloned().unwrap_or_default();
        // The value is one atom or a balanced form (`(_ bv5 8)`,
        // `(- 3)`); keep it as text.
        let mut j = i + 2;
        let mut depth = 0i64;
        let mut value = Vec::new();
        while j < tokens.len() {
            let t = &tokens[j];
            if t == "(" {
                depth += 1;
            } else if t == ")" {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            value.push(t.clone());
            j += 1;
        }
        out.push((name, value.join(" ")));
        i = j + 1;
    }
    Ok(out)
}

fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for c in text.chars() {
        match c {
            '(' | ')' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                out.push(c.to_string());
            }
            c if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// A bitvector literal from the model as an unsigned integer.
pub fn parse_bv(text: &str) -> Option<u128> {
    let t = text.trim();
    if let Some(hex) = t.strip_prefix("#x") {
        return u128::from_str_radix(hex, 16).ok();
    }
    if let Some(bin) = t.strip_prefix("#b") {
        return u128::from_str_radix(bin, 2).ok();
    }
    // `(_ bv5 8)`
    let inner = t.strip_prefix("(_ bv")?;
    let digits: String = inner.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multiline_value_list() {
        let v = parse_value_list("((a #x0000000000000000)\n (b #x0000000000000001))\n").unwrap();
        assert_eq!(v, vec![("a".into(), "#x0000000000000000".into()), ("b".into(), "#x0000000000000001".into())]);
    }

    #[test]
    fn parses_bv_forms() {
        assert_eq!(parse_bv("#xff"), Some(255));
        assert_eq!(parse_bv("#b101"), Some(5));
        assert_eq!(parse_bv("(_ bv7 8)"), Some(7));
    }
}
