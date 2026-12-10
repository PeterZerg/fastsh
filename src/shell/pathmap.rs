use std::path::PathBuf;

use super::preprocess::msys_drive_exists;

enum Mapped {
    Temp(String),
    Drive(String),
}

#[cfg(test)]
thread_local! {
    static TEST_TEMP: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// The directory Git Bash mounts as `/tmp` (`GetTempPath` order: `TMP`, then `TEMP`, empty values
/// skipped), with forward slashes and no trailing slash. Rule A and Rule B both read it here.
fn temp_from(get: impl Fn(&str) -> Option<String>) -> Option<String> {
    ["TMP", "TEMP"]
        .iter()
        .filter_map(|k| get(k))
        .find(|t| !t.is_empty())
        .map(|t| t.replace('\\', "/").trim_end_matches('/').to_string())
}

fn temp_dir() -> Option<String> {
    #[cfg(test)]
    if let Some(t) = TEST_TEMP.with(|t| t.borrow().clone()) {
        return Some(t);
    }
    temp_from(|k| std::env::var(k).ok())
}

/// Maps a leading `/tmp` or `/mnt/<d>` that ends where `at_end` says; returns the mapping and bytes consumed.
fn prefix(
    s: &str,
    at_end: impl Fn(Option<u8>) -> bool,
    drive_exists: impl Fn(u8) -> bool,
    temp: Option<&str>,
) -> Option<(Mapped, usize)> {
    let b = s.as_bytes();
    if let Some(t) = temp {
        if s.starts_with("/tmp") && at_end(b.get(4).copied()) {
            return Some((Mapped::Temp(t.to_string()), 4));
        }
    }
    if s.starts_with("/mnt/")
        && b.get(5).is_some_and(u8::is_ascii_alphabetic)
        && at_end(b.get(6).copied())
        && drive_exists(b[5])
    {
        let drive = b[5].to_ascii_uppercase() as char;
        let slash = if b.get(6) == Some(&b'/') { "" } else { "/" };
        return Some((Mapped::Drive(format!("{drive}:{slash}")), 6));
    }
    None
}

fn map_word_with(s: &str, temp: Option<&str>, drive_exists: impl Fn(u8) -> bool) -> Option<String> {
    let (m, n) = prefix(
        s,
        |c| matches!(c, None | Some(b'/' | b'\\')),
        drive_exists,
        temp,
    )?;
    let (Mapped::Temp(head) | Mapped::Drive(head)) = m;
    Some(format!("{head}{}", &s[n..]))
}

/// Operand rule: a whole path argument that starts with `/tmp` or `/mnt/<d>`.
pub(super) fn map_word(s: &str) -> Option<String> {
    map_word_with(s, temp_dir().as_deref(), msys_drive_exists)
}

pub(super) fn map_operand(raw: &str) -> Option<PathBuf> {
    map_word(raw).map(|m| super::normalize_windows_path(&m))
}

fn dq_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        if matches!(c, '\\' | '"' | '$' | '`') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Command-text rule for an unquoted word that starts at `cmd[i]`; pushes the
/// replacement onto `out` and returns the bytes consumed. The rest of the word is copied by the caller.
pub(super) fn rewrite_at(cmd: &str, i: usize, out: &mut String) -> Option<usize> {
    let (m, n) = prefix(
        &cmd[i..],
        |c| {
            c.is_none_or(|c| {
                matches!(
                    c,
                    b'/' | b' '
                        | b'\t'
                        | b'\n'
                        | b'\r'
                        | b'|'
                        | b'&'
                        | b';'
                        | b'<'
                        | b'>'
                        | b'('
                        | b')'
                )
            })
        },
        msys_drive_exists,
        temp_dir().as_deref(),
    )?;
    match m {
        Mapped::Temp(t) => {
            out.push('"');
            out.push_str(&dq_escape(&t));
            out.push('"');
        }
        Mapped::Drive(d) => out.push_str(&d),
    }
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::preprocess_command;

    const T: &str = "C:/Users/A B/Temp";

    fn with_temp<R>(temp: &str, f: impl FnOnce() -> R) -> R {
        TEST_TEMP.with(|t| *t.borrow_mut() = Some(temp.to_string()));
        let r = f();
        TEST_TEMP.with(|t| *t.borrow_mut() = None);
        r
    }

    #[test]
    fn map_word_table() {
        let drives = |d: u8| d.eq_ignore_ascii_case(&b'c');
        let m = |s| map_word_with(s, Some(T), drives);
        assert_eq!(m("/tmp").as_deref(), Some(T));
        assert_eq!(m("/tmp/a b").as_deref(), Some("C:/Users/A B/Temp/a b"));
        assert_eq!(m("/tmpx"), None);
        assert_eq!(m("/mnt/c").as_deref(), Some("C:/"));
        assert_eq!(m("/mnt/c/x").as_deref(), Some("C:/x"));
        assert_eq!(m("/mnt/q/x"), None);
        assert_eq!(m("/mnt/cd/x"), None);
        assert_eq!(map_word_with("/tmp/x", None, drives), None);
    }

    #[test]
    fn tmp_wins_over_temp_and_empty_values_are_skipped() {
        let pick = |tmp: Option<&str>, temp: Option<&str>| {
            temp_from(|k| match k {
                "TMP" => tmp.map(str::to_string),
                _ => temp.map(str::to_string),
            })
        };
        assert_eq!(pick(Some("C:\\a"), Some("C:\\b")).as_deref(), Some("C:/a"));
        assert_eq!(pick(None, Some("C:\\b\\")).as_deref(), Some("C:/b"));
        assert_eq!(pick(Some(""), Some("C:\\b")).as_deref(), Some("C:/b"));
        assert_eq!(pick(Some(""), Some("")), None);
        assert_eq!(pick(None, None), None);
    }

    #[test]
    fn command_text_rewrites_only_unquoted_word_starts() {
        with_temp(T, || {
            assert_eq!(preprocess_command("cd /tmp"), "cd \"C:/Users/A B/Temp\"");
            assert_eq!(
                preprocess_command("ls /tmp/x && cat /tmp"),
                "ls \"C:/Users/A B/Temp\"/x && cat \"C:/Users/A B/Temp\""
            );
            assert_eq!(
                preprocess_command("echo \"/tmp\" '/tmp' /tmp"),
                "echo \"/tmp\" '/tmp' \"C:/Users/A B/Temp\""
            );
            assert_eq!(
                preprocess_command("ls /tmpx a=/tmp x,/tmp"),
                "ls /tmpx a=/tmp x,/tmp"
            );
            assert_eq!(preprocess_command("ls >/tmp"), "ls >\"C:/Users/A B/Temp\"");
        });
    }

    #[test]
    fn temp_with_shell_specials_is_escaped() {
        with_temp("C:/a$b`c d", || {
            assert_eq!(preprocess_command("ls /tmp/x"), "ls \"C:/a\\$b\\`c d\"/x");
        });
    }
}
