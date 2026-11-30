//! Pasted file lists. Copying files in a file manager and pasting them into a
//! terminal gives one path (or `file://` URI) per line. Claude Code copes with
//! that, but most agents (OpenCode, shells) see several lines of text. When a
//! paste is nothing but files, rewrite it the way terminals do for a drop:
//! shell-escaped paths separated by spaces, with a trailing space.

use std::path::{Path, PathBuf};

/// The paste rewritten as a space-separated path list, or `None` to leave it
/// alone. Plain paths are only accepted if they exist, so ordinary text that
/// happens to look like paths passes through untouched.
#[allow(dead_code)]
pub fn file_list(text: &str) -> Option<String> {
    file_list_in(text, None)
}

/// Like [`file_list`], but also resolves relative paths against `cwd`.
pub fn file_list_in(text: &str, cwd: Option<&Path>) -> Option<String> {
    let lines = split_lines(text);
    if lines.is_empty() {
        return None;
    }

    if let Some(paths) = parse_uri_lines(&lines) {
        return Some(format_paths(&paths));
    }

    let mut any_uri = false;
    let mut paths = Vec::with_capacity(lines.len());
    for line in &lines {
        if let Some(p) = from_uri(line) {
            any_uri = true;
            paths.push(p);
            continue;
        }
        let candidate = unquote(line);
        if let Some(expanded) = expand_tilde(candidate).filter(|p| p.exists()) {
            paths.push(expanded.to_string_lossy().into_owned());
        } else if candidate.starts_with('/') && Path::new(candidate).exists() {
            paths.push(candidate.to_string());
        } else if let Some(dir) = cwd
            && !candidate.is_empty()
            && dir.join(candidate).exists()
        {
            paths.push(candidate.to_string());
        } else {
            return None;
        }
    }
    // A single plain path is already fine as it is.
    if paths.len() == 1 && !any_uri {
        return None;
    }
    Some(format_paths(&paths))
}

/// Collapse multi-line text into a single space-separated line.
pub fn one_line(text: &str) -> String {
    split_lines(text).join(" ")
}

/// Returns `true` when `pasted` is a line-by-line representation (full paths,
/// `file://` URIs, or basenames) of the `text/uri-list` /
/// `x-special/gnome-copied-files` payload in `uri_text`.
pub fn uris_match_paste(uri_text: &str, pasted: &str) -> bool {
    let uri_lines = split_lines(uri_text);
    let Some(uri_paths) = parse_uri_lines(&uri_lines) else {
        return false;
    };
    let pasted_lines = split_lines(pasted);
    if pasted_lines.len() != uri_paths.len() || pasted_lines.is_empty() {
        return false;
    }
    pasted_lines.iter().zip(uri_paths.iter()).all(|(pasted_line, uri_path)| {
        let p = unquote(pasted_line);
        let basename = Path::new(uri_path).file_name().and_then(|n| n.to_str());
        p == uri_path
            || basename == Some(p)
            || from_uri(p).as_deref() == Some(uri_path.as_str())
    })
}

fn split_lines(text: &str) -> Vec<&str> {
    // Terminals often turn newlines into CR on paste (Alacritty, tmux).
    text.split(['\r', '\n']).map(str::trim).filter(|l| !l.is_empty()).collect()
}

/// Parses `text/uri-list` (with optional `#` comments) and
/// `x-special/gnome-copied-files` (`copy`/`cut` header followed by URIs).
fn parse_uri_lines(lines: &[&str]) -> Option<Vec<String>> {
    let rest = match lines.first().copied() {
        Some("copy" | "cut") if lines.len() > 1 => &lines[1..],
        _ => lines,
    };
    let mut paths = Vec::with_capacity(rest.len());
    for line in rest {
        if line.starts_with('#') {
            continue;
        }
        paths.push(from_uri(line)?);
    }
    (!paths.is_empty()).then_some(paths)
}

fn format_paths(paths: &[String]) -> String {
    let mut out = paths.iter().map(|p| escape(p)).collect::<Vec<_>>().join(" ");
    out.push(' ');
    out
}

fn unquote(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('\'') && s.ends_with('\'')) || (s.starts_with('"') && s.ends_with('"')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn expand_tilde(s: &str) -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from)?;
    if s == "~" {
        Some(home)
    } else {
        s.strip_prefix("~/").map(|rest| home.join(rest))
    }
}

/// `file:///a%20b` or `file://host/a%20b` to `/a b`.
fn from_uri(s: &str) -> Option<String> {
    let rest = s.strip_prefix("file://")?;
    let path = &rest[rest.find('/')?..];
    let bytes = percent_decode(path)?;
    String::from_utf8(bytes).ok()
}

fn percent_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    Some(out)
}

/// Backslash-escape shell metacharacters, as kitty and Ghostty do for drops.
fn escape(p: &str) -> String {
    let mut out = String::with_capacity(p.len());
    for c in p.chars() {
        if c.is_whitespace() || "\\'\"`$&|;<>()[]{}*?!#~".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_become_escaped_paths() {
        let text = "file:///home/j/My%20Shot.png\nfile:///tmp/a(1).txt\n";
        assert_eq!(file_list(text).unwrap(), "/home/j/My\\ Shot.png /tmp/a\\(1\\).txt ");
    }

    #[test]
    fn uri_with_host() {
        assert_eq!(file_list("file://laptop/etc/hosts").unwrap(), "/etc/hosts ");
    }

    #[test]
    fn cr_separated() {
        let text = "file:///a.png\r\rfile:///b.png\r\r";
        assert_eq!(file_list(text).unwrap(), "/a.png /b.png ");
    }

    #[test]
    fn existing_paths_one_per_line() {
        let dir = std::env::temp_dir();
        let a = dir.join("rdr paste a");
        let b = dir.join("rdr-paste-b");
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        let text = format!("{}\r\n{}\r\n", a.display(), b.display());
        let want = format!("{} {} ", escape(&a.to_string_lossy()), b.display());
        assert_eq!(file_list(&text).unwrap(), want);
        let _ = std::fs::remove_file(a);
        let _ = std::fs::remove_file(b);
    }

    #[test]
    fn gnome_copied_files_and_comments() {
        let text = "copy\n# comment\nfile:///tmp/a%201.png\nfile:///tmp/b.png\n";
        assert_eq!(file_list(text).unwrap(), "/tmp/a\\ 1.png /tmp/b.png ");
        let cut = "cut\nfile:///tmp/c.txt\n";
        assert_eq!(file_list(cut).unwrap(), "/tmp/c.txt ");
    }

    #[test]
    fn relative_and_quoted_paths_with_cwd() {
        let dir = std::env::temp_dir().join("rdr-paste-rel-test");
        let _ = std::fs::create_dir_all(&dir);
        let a = dir.join("one two.txt");
        let b = dir.join("three.txt");
        std::fs::write(&a, "").unwrap();
        std::fs::write(&b, "").unwrap();
        let text = "'one two.txt'\n\"three.txt\"\n";
        assert_eq!(
            file_list_in(text, Some(&dir)).unwrap(),
            "one\\ two.txt three.txt "
        );
        // Single relative path is still left alone.
        assert_eq!(file_list_in("three.txt", Some(&dir)), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn uris_match_paste_basenames_and_paths() {
        let uris = "copy\nfile:///tmp/My%20Shot.png\nfile:///tmp/b.txt\n";
        assert!(uris_match_paste(uris, "My Shot.png\nb.txt\n"));
        assert!(uris_match_paste(uris, "/tmp/My Shot.png\n/tmp/b.txt"));
        assert!(!uris_match_paste(uris, "other.png\nb.txt"));
        assert!(!uris_match_paste(uris, "My Shot.png"));
    }

    #[test]
    fn one_line_collapses_breaks() {
        assert_eq!(one_line("  foo \r\n  bar \n\n baz  "), "foo bar baz");
        assert_eq!(one_line("single"), "single");
    }

    #[test]
    fn leaves_other_text_alone() {
        assert_eq!(file_list("hello\nworld"), None);
        assert_eq!(file_list("/no/such/path/x\n/no/such/path/y"), None);
        assert_eq!(file_list("/etc/hosts"), None);
        assert_eq!(file_list("/etc/hosts\nsome text"), None);
        assert_eq!(file_list("copy\nhello"), None);
        assert_eq!(file_list(""), None);
        assert_eq!(file_list("file:///bad%zz"), None);
    }
}
