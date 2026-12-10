use deno_task_shell::parser::{self, SequentialList};

use super::preprocess::{
    preprocess_arithmetic, preprocess_command, preprocess_param_expansions,
    validate_shell_complexity,
};

/// Failure of the fastsh syntax chain. Only `Parse` means the parser itself rejected the text.
pub(super) enum ChainErr {
    Early(String),
    Parse(String),
}

impl ChainErr {
    pub(super) fn message(self) -> String {
        match self {
            Self::Early(m) | Self::Parse(m) => m,
        }
    }
}

/// Complexity check, preprocessing and parse, exactly as `run_command` applies them.
pub(super) fn parse_chain(cmd: &str) -> Result<SequentialList, ChainErr> {
    validate_shell_complexity(cmd).map_err(ChainErr::Early)?;
    let normalized = preprocess_command(cmd);
    let params = preprocess_param_expansions(&normalized).map_err(ChainErr::Early)?;
    let arith = preprocess_arithmetic(&params).map_err(ChainErr::Early)?;
    parser::parse(&arith).map_err(|e| ChainErr::Parse(format!("shell parse error: {e}")))
}

/// True when fastsh runs `cmd` itself. Pure: no subprocess, no filesystem access.
pub(crate) fn syntax_supported(cmd: &str) -> bool {
    !has_heredoc(cmd) && parse_chain(cmd).is_ok()
}

enum Frame {
    Sub(u32),
    Tick,
    Dq,
}

fn is_word_start(b: &[u8], i: usize) -> bool {
    i == 0
        || matches!(
            b[i - 1],
            b' ' | b'\t' | b'\n' | b';' | b'|' | b'&' | b'(' | b')' | b'`' | b'<' | b'>'
        )
}

/// Index just past the parenthesis group that opens at `b[open]`.
fn skip_parens(b: &[u8], open: usize) -> usize {
    let mut depth = 0u32;
    let mut i = open;
    while i < b.len() {
        match b[i] {
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// Detects a heredoc operator that bash would execute. One linear pass over an
/// explicit frame stack; heredoc bodies are never scanned.
pub(crate) fn has_heredoc(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    let mut stack: Vec<Frame> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let c = b[i];
        let in_dq = matches!(stack.last(), Some(Frame::Dq));
        match c {
            b'\\' => {
                i += 2;
                continue;
            }
            b'"' if in_dq => {
                stack.pop();
            }
            b'"' => stack.push(Frame::Dq),
            b'\'' if !in_dq => {
                let ansi_c = i > 0 && b[i - 1] == b'$';
                let mut j = i + 1;
                while j < b.len() && b[j] != b'\'' {
                    j += if ansi_c && b[j] == b'\\' { 2 } else { 1 };
                }
                i = j + 1;
                continue;
            }
            b'`' => {
                if matches!(stack.last(), Some(Frame::Tick)) {
                    stack.pop();
                } else {
                    stack.push(Frame::Tick);
                }
            }
            b'$' if b.get(i + 1) == Some(&b'(') => {
                if b.get(i + 2) == Some(&b'(') {
                    i = skip_parens(b, i + 1);
                } else {
                    stack.push(Frame::Sub(0));
                    i += 2;
                }
                continue;
            }
            _ if in_dq => {}
            b'#' if is_word_start(b, i) => {
                i = b[i..]
                    .iter()
                    .position(|&x| x == b'\n')
                    .map_or(b.len(), |p| i + p);
                continue;
            }
            b'(' if b.get(i + 1) == Some(&b'(') && is_word_start(b, i) => {
                i = skip_parens(b, i);
                continue;
            }
            b'(' => {
                if let Some(Frame::Sub(depth)) = stack.last_mut() {
                    *depth += 1;
                }
            }
            b')' => {
                if let Some(Frame::Sub(depth)) = stack.last_mut() {
                    if *depth == 0 {
                        stack.pop();
                    } else {
                        *depth -= 1;
                    }
                }
            }
            b'<' if b.get(i + 1) == Some(&b'<') => {
                if b.get(i + 2) == Some(&b'<') {
                    i += 3;
                    continue;
                }
                let mut j = i + 2;
                if b.get(j) == Some(&b'-') {
                    j += 1;
                }
                while matches!(b.get(j), Some(b' ' | b'\t')) {
                    j += 1;
                }
                if b.get(j)
                    .is_some_and(|x| !x.is_ascii_whitespace() && !b"<>|&;()".contains(x))
                {
                    return true;
                }
                i = j;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heredoc_detected() {
        for s in [
            "cat <<EOF\nx\nEOF",
            "cat <<-'EOF'",
            "git commit -m \"$(cat <<'EOF'\nmsg\nEOF\n)\"",
            "echo \"`cat <<EOF`\"",
            "echo a#<<EOF",
            "cat << EOF",
            "echo $'it\\'s'; cat <<EOF",
            "cat <<-\tEOF\n\tx\n\tEOF",
            "cat <<EOF\r\nx\r\nEOF\r\n",
            "echo \"$(echo \")\"; cat <<EOF",
        ] {
            assert!(has_heredoc(s), "{s}");
        }
    }

    #[test]
    fn heredoc_not_detected() {
        for s in [
            "echo ok # <<EOF",
            "echo x >#<<EOF",
            "echo $'a\\'<<EOF'",
            "echo \\<<EOF",
            "echo '<<EOF' \"<<EOF\"",
            "cat <<<w",
            "echo $((1 << 4))",
            "((x <<= 1))",
            "echo $(echo $((1 << 4)))",
            "echo hi",
        ] {
            assert!(!has_heredoc(s), "{s}");
        }
    }

    #[test]
    fn complexity_scan_stays_active_without_a_heredoc() {
        let long = format!("{}b", "a | ".repeat(100));
        assert!(matches!(parse_chain(&long), Err(ChainErr::Early(_))));
        assert!(has_heredoc(&format!("cat <<'EOF'\n{long}\nEOF")));
    }

    #[test]
    fn syntax_supported_follows_the_fastsh_chain() {
        assert!(syntax_supported("ls -la"));
        assert!(syntax_supported("echo $((1 << 4))"));
        assert!(!syntax_supported("for i in 1 2; do echo $i; done"));
        assert!(!syntax_supported("echo ${arr[0]}"));
        assert!(!syntax_supported("cat <<EOF\nx\nEOF"));
    }
}
