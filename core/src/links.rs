//! Ctrl+click on a URL or file path inside a pane opens it with the desktop
//! opener. Relative paths resolve against the pane's own working directory,
//! which the outer terminal cannot know.

use std::path::{Path, PathBuf};

use crate::launcher;

/// What a clicked token resolved to.
#[derive(Debug, PartialEq, Eq)]
pub enum Target {
    Url(String),
    File { path: PathBuf, line: Option<usize> },
}

/// Characters that never belong to a link or path token.
fn is_delim(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\''
                | '`'
                | '<'
                | '>'
                | '|'
                | '│'
                | '─'
                | '('
                | ')'
                | '['
                | ']'
                | '{'
                | '}'
                | '—'
                | '–'
                | '―'
                | '‒'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '…'
        )
}

/// The visible text of `row`, joined with neighbouring soft-wrapped rows,
/// plus the char index of (`row`, `col`) in it.
pub fn line_at(screen: &vt100::Screen, row: u16, col: u16) -> Option<(Vec<char>, usize)> {
    let (_, cols) = screen.size();
    let mut start = row;
    while start > 0 && screen.row_wrapped(start - 1) {
        start -= 1;
    }
    let mut end = row;
    while screen.row_wrapped(end) && screen.cell(end + 1, 0).is_some() {
        end += 1;
    }
    let mut chars = Vec::new();
    let mut hit = None;
    for r in start..=end {
        for c in 0..cols.get() {
            let cell = screen.cell(r, c)?;
            if cell.is_wide_continuation() {
                if r == row && c == col {
                    hit = Some(chars.len().saturating_sub(1));
                }
                continue;
            }
            if r == row && c == col {
                hit = Some(chars.len());
            }
            let s = cell.contents();
            if s.is_empty() {
                chars.push(' ');
            } else {
                chars.extend(s.chars());
            }
        }
    }
    Some((chars, hit?))
}

/// The link-ish token covering `idx`, with surrounding punctuation and any
/// trailing `:line`, `:line:col`, or `:line-end` stripped, plus the starting
/// line number when present.
pub fn split_token_at(line: &[char], idx: usize) -> Option<(String, Option<usize>)> {
    if idx >= line.len() || is_delim(line[idx]) {
        return None;
    }
    let mut s = idx;
    while s > 0 && !is_delim(line[s - 1]) {
        s -= 1;
    }
    let mut e = idx + 1;
    while e < line.len() && !is_delim(line[e]) {
        e += 1;
    }
    let raw: String = line[s..e].iter().collect();
    // Markdown bullets and prose punctuation around the word.
    let trimmed = raw.trim_start_matches(['*', '•', ',', ';']).trim_end_matches(['.', ',', ':', ';', '!', '?', '*']);
    let (tok, line_num) = if trimmed.contains("://") || is_localhost_url(trimmed) {
        (trimmed, None)
    } else {
        split_line_suffix(trimmed)
    };
    (!tok.is_empty()).then(|| (tok.to_string(), line_num))
}

fn is_localhost_url(tok: &str) -> bool {
    let Some((host, rest)) = tok.split_once(':') else { return false };
    let port = rest.split(['/', '?', '#']).next().unwrap_or_default();
    host.eq_ignore_ascii_case("localhost")
        && port.bytes().all(|c| c.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

/// Parses `127` or `127-182` as the starting line number.
fn parse_line_part(s: &str) -> Option<usize> {
    let first = match s.split_once('-') {
        Some((a, b)) if !a.is_empty() && !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit()) => a,
        Some(_) => return None,
        None => s,
    };
    if first.is_empty() || !first.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    first.parse().ok()
}

/// `src/app.rs:120:5` -> `("src/app.rs", Some(120))`
/// `scripts/foo.py:127-182` -> `("scripts/foo.py", Some(127))`
fn split_line_suffix(tok: &str) -> (&str, Option<usize>) {
    let mut t = tok;
    let mut line = None;
    for _ in 0..3 {
        match t.rsplit_once(':') {
            Some((head, tail)) if !head.is_empty() => {
                if let Some(n) = parse_line_part(tail) {
                    line = Some(n);
                    t = head;
                } else {
                    break;
                }
            }
            _ => break,
        }
    }
    (t, line)
}

/// Turns a token into something openable: a web URL, or an existing file
/// or directory (relative paths are taken from `cwd`).
pub fn resolve(tok: &str, line: Option<usize>, cwd: &Path) -> Option<Target> {
    if tok.starts_with("http://") || tok.starts_with("https://") {
        return Some(Target::Url(tok.to_string()));
    }
    if is_localhost_url(tok) {
        return Some(Target::Url(format!("http://{tok}")));
    }
    let path = if let Some(p) = tok.strip_prefix("file://") {
        PathBuf::from(p)
    } else if let Some(rest) = tok.strip_prefix("~/") {
        dirs::home_dir()?.join(rest)
    } else {
        let p = PathBuf::from(tok);
        if p.is_absolute() { p } else { cwd.join(p) }
    };
    path.exists().then_some(Target::File { path, line })
}

/// Builds the command to open `path` at `line` in `$EDITOR` (defaulting to
/// `nvim`), wrapped in a terminal window when the editor runs in a terminal.
fn editor_argv(path: &Path, line: usize, editor_env: Option<&str>, term_base: Option<&[String]>) -> Option<Vec<String>> {
    let mut editor: Vec<String> = editor_env
        .map(|s| s.split_whitespace().map(String::from).collect())
        .filter(|v: &Vec<String>| !v.is_empty())
        .unwrap_or_else(|| vec!["nvim".into()]);
    let prog_name = Path::new(&editor[0])
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if matches!(prog_name.as_str(), "code" | "codium") {
        editor.push("--goto".into());
        editor.push(format!("{}:{line}", path.display()));
        return Some(editor);
    }
    if matches!(prog_name.as_str(), "hx" | "helix") {
        editor.push(format!("{}:{line}", path.display()));
    } else {
        editor.push(format!("+{line}"));
        editor.push(path.display().to_string());
    }
    term_base.map(|base| launcher::exec_argv(base, &editor))
}

/// Hands the target to the desktop opener (or editor at `:line`) without
/// blocking the UI.
pub fn open(target: &Target, configured_terminal: Option<&str>) -> std::io::Result<()> {
    let mut cmd = match target {
        Target::File { path, line: Some(line) } if !path.is_dir() => {
            let editor_env = std::env::var("EDITOR").ok();
            let env_terminal = std::env::var("TERMINAL").ok();
            let term_base = launcher::resolve(None, configured_terminal, env_terminal.as_deref(), launcher::on_path);
            if let Some(argv) = editor_argv(path, *line, editor_env.as_deref(), term_base.as_deref()) {
                let mut c = std::process::Command::new(&argv[0]);
                c.args(&argv[1..]);
                c
            } else {
                opener_command(path.as_os_str())
            }
        }
        Target::Url(u) => opener_command(std::ffi::OsStr::new(u.as_str())),
        Target::File { path, .. } => opener_command(path.as_os_str()),
    };
    let mut child = cmd
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

fn opener_command(arg: &std::ffi::OsStr) -> std::process::Command {
    let opener = if cfg!(target_os = "macos") { "open" } else { "xdg-open" };
    let mut c = std::process::Command::new(opener);
    c.arg(arg);
    c
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tok(s: &str, at: &str) -> Option<String> {
        split_tok(s, at).map(|(t, _)| t)
    }

    fn split_tok(s: &str, at: &str) -> Option<(String, Option<usize>)> {
        let line: Vec<char> = s.chars().collect();
        let byte = s.find(at).unwrap();
        split_token_at(&line, s[..byte].chars().count())
    }

    #[test]
    fn token_strips_prose_punctuation() {
        let s = "• Summary Metrics JSON: sub-01_ses-01_fnirs_report.json.";
        assert_eq!(tok(s, "fnirs").as_deref(), Some("sub-01_ses-01_fnirs_report.json"));
        let s = "Figure: sub-01_analysis.png (includes SCI bars,";
        assert_eq!(tok(s, "analysis").as_deref(), Some("sub-01_analysis.png"));
        assert_eq!(tok("see `src/app.rs:120:5` here", "app").as_deref(), Some("src/app.rs"));
        assert_eq!(tok("**docs/README.md**", "README").as_deref(), Some("docs/README.md"));
        assert_eq!(tok("a  b", " b").as_deref(), None);
    }

    #[test]
    fn split_token_extracts_lines_and_ranges() {
        assert_eq!(
            split_tok("scripts/evaluate_thematic_validation.py:127-182", "evaluate"),
            Some(("scripts/evaluate_thematic_validation.py".into(), Some(127)))
        );
        assert_eq!(split_tok("see `src/app.rs:120:5` here", "app"), Some(("src/app.rs".into(), Some(120))));
        assert_eq!(
            split_tok("src/app.rs:120:5-130:10", "app"),
            Some(("src/app.rs".into(), Some(120)))
        );
        assert_eq!(split_tok("src/app.rs:42", "app"), Some(("src/app.rs".into(), Some(42))));
        assert_eq!(split_tok("src/app.rs", "app"), Some(("src/app.rs".into(), None)));
    }

    #[test]
    fn editor_argv_builds_terminal_and_gui_commands() {
        let p = Path::new("/tmp/foo.py");
        let kitty = vec!["kitty".to_string()];
        assert_eq!(
            editor_argv(p, 127, None, Some(&kitty)),
            Some(vec!["kitty".into(), "nvim".into(), "+127".into(), "/tmp/foo.py".into()])
        );
        let alacritty = vec!["alacritty".to_string()];
        assert_eq!(
            editor_argv(p, 127, Some("nvim"), Some(&alacritty)),
            Some(vec!["alacritty".into(), "-e".into(), "nvim".into(), "+127".into(), "/tmp/foo.py".into()])
        );
        assert_eq!(
            editor_argv(p, 127, Some("hx"), Some(&kitty)),
            Some(vec!["kitty".into(), "hx".into(), "/tmp/foo.py:127".into()])
        );
        assert_eq!(
            editor_argv(p, 127, Some("code"), None),
            Some(vec!["code".into(), "--goto".into(), "/tmp/foo.py:127".into()])
        );
        assert_eq!(editor_argv(p, 127, None, None), None);
    }

    #[test]
    fn token_keeps_urls_whole() {
        let s = "go to <https://example.com/a:b?x=1>.";
        assert_eq!(tok(s, "example").as_deref(), Some("https://example.com/a:b?x=1"));
        assert_eq!(tok("https://x.org/p.", "x.org").as_deref(), Some("https://x.org/p"));
    }

    #[test]
    fn localhost_port_opens_as_http_url() {
        for address in ["localhost:8787", "localhost:8787/status?ready=1#details"] {
            let text: Vec<char> = format!("Visit ({address}).").chars().collect();
            for idx in 7..7 + address.len() {
                let (token, line) = split_token_at(&text, idx).unwrap();
                assert_eq!(token, address);
                assert_eq!(line, None);
                assert_eq!(resolve(&token, line, Path::new(".")), Some(Target::Url(format!("http://{address}"))));
            }
        }
    }

    #[test]
    fn resolve_against_cwd() {
        let dir = std::env::temp_dir().join(format!("rdr-links-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("fig.png"), b"").unwrap();
        assert_eq!(
            resolve("fig.png", Some(42), &dir),
            Some(Target::File { path: dir.join("fig.png"), line: Some(42) })
        );
        assert_eq!(resolve("missing.png", None, &dir), None);
        assert_eq!(resolve("https://a.b/c", None, &dir), Some(Target::Url("https://a.b/c".into())));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn token_splits_on_typographic_dashes_and_quotes() {
        assert_eq!(
            tok("Yes—manuscripts/paper4_opensciencepipe_landmark/main.pdf", "manuscripts").as_deref(),
            Some("manuscripts/paper4_opensciencepipe_landmark/main.pdf")
        );
        assert_eq!(
            tok("see docs/a.md–updated and “docs/guide.md”", "docs/a.md").as_deref(),
            Some("docs/a.md")
        );
        assert_eq!(
            tok("see docs/a.md–updated and “docs/guide.md”", "guide").as_deref(),
            Some("docs/guide.md")
        );
        assert_eq!(
            tok("Yes—manuscripts/paper-4/main.pdf", "paper-4").as_deref(),
            Some("manuscripts/paper-4/main.pdf")
        );
    }

    #[test]
    fn line_joins_soft_wrapped_rows() {
        let mut p = vt100::Parser::new(3.try_into().unwrap(), 10.try_into().unwrap(), 0);
        p.process(b"x abcdefghijkl.png y");
        let s = p.screen();
        let (line, idx) = line_at(s, 1, 2).unwrap();
        assert_eq!(split_token_at(&line, idx), Some(("abcdefghijkl.png".into(), None)));
    }
}
