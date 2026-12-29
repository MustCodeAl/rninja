use crate::error::ParseError;
use std::collections::HashMap;

/// Simple line-based lexer for ninja files
#[derive(Debug)]
pub struct Lexer<'a> {
    lines: std::iter::Peekable<std::str::Lines<'a>>,
    line_number: usize,
}

impl<'a> Lexer<'a> {
    pub fn new(content: &'a str) -> Self {
        Self {
            lines: content.lines().peekable(),
            line_number: 0,
        }
    }

    pub fn line_number(&self) -> usize {
        self.line_number
    }

    /// Peek at the next line without consuming it
    pub fn peek_line(&mut self) -> Option<&str> {
        self.lines.peek().copied()
    }

    /// Get the next logical line (handling $ line continuations)
    pub fn next_line(&mut self) -> Option<String> {
        let mut result = self.lines.next()?.to_owned();
        self.line_number += 1;
        // Each $$ is a literal dollar. Only an unpaired $ eats the newline
        // and the indentation that follows it, even in the middle of a path.
        while result.bytes().rev().take_while(|&b| b == b'$').count() % 2 == 1 {
            let Some(line) = self.lines.next() else { break };
            self.line_number += 1;
            result.pop();
            result.push_str(line.trim_start_matches(' '));
        }
        Some(result)
    }
}

fn simple_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-')
}

fn name(c: char) -> bool {
    simple_name(c) || c == '.'
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvalMode {
    Value,
    Path,
}

/// Ninja's ReadEvalString treats delimiters as syntax only in paths. Emit
/// variable values directly so their contents cannot become new tokens.
fn read_eval_string(
    input: &mut &str,
    mode: EvalMode,
    mut lookup: impl FnMut(&str, &mut String),
) -> Result<String, &'static str> {
    const BAD_ESCAPE: &str = "bad $-escape (literal $ must be written as $$)";
    let mut result = String::new();
    loop {
        let end = match mode {
            EvalMode::Path => input.find(['$', ' ', ':', '|']),
            EvalMode::Value => input.find('$'),
        }
        .unwrap_or(input.len());
        result.push_str(&input[..end]);
        *input = &input[end..];
        let Some(rest) = input.strip_prefix('$') else {
            break;
        };
        match rest.as_bytes().first() {
            Some(b'$' | b' ' | b':') => {
                result.push_str(&rest[..1]);
                *input = &rest[1..];
            }
            Some(b'{') => {
                let (key, tail) = rest[1..].split_once('}').ok_or(BAD_ESCAPE)?;
                if key.is_empty() || !key.chars().all(name) {
                    return Err(BAD_ESCAPE);
                }
                lookup(key, &mut result);
                *input = tail;
            }
            _ => {
                let tail = rest.trim_start_matches(simple_name);
                let len = rest.len() - tail.len();
                if len == 0 {
                    return Err(BAD_ESCAPE);
                }
                lookup(&rest[..len], &mut result);
                *input = tail;
            }
        }
    }
    Ok(result)
}

pub(crate) fn expand(
    mut value: &str,
    lookup: impl FnMut(&str, &mut String),
) -> Result<String, &'static str> {
    read_eval_string(&mut value, EvalMode::Value, lookup)
}

/// Read groups of paths and the punctuation between them in a logical line.
pub(super) struct PathReader<'a> {
    rest: &'a str,
    line: usize,
    globals: &'a HashMap<String, String>,
    locals: Option<&'a HashMap<String, String>>,
}

impl<'a> PathReader<'a> {
    pub(super) fn new(
        rest: &'a str,
        line: usize,
        globals: &'a HashMap<String, String>,
        locals: Option<&'a HashMap<String, String>>,
    ) -> Self {
        Self {
            rest: rest.trim_start_matches(' '),
            line,
            globals,
            locals,
        }
    }

    pub(super) fn error(&self, message: &str) -> ParseError {
        ParseError::Syntax {
            line: self.line,
            message: message.to_owned(),
        }
    }

    pub(super) fn eat(&mut self, token: &str) -> bool {
        if token == "|" && (self.rest.starts_with("||") || self.rest.starts_with("|@")) {
            return false;
        }
        if let Some(rest) = self.rest.strip_prefix(token) {
            self.rest = rest.trim_start_matches(' ');
            return true;
        }
        false
    }

    /// Read a rule identifier.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError::Syntax`] if no valid identifier is present.
    pub(super) fn read_ident(&mut self) -> Result<String, ParseError> {
        let tail = self.rest.trim_start_matches(name);
        let ident = &self.rest[..self.rest.len() - tail.len()];
        if ident.is_empty() {
            return Err(self.error("expected build command name"));
        }
        self.rest = tail.trim_start_matches(' ');
        Ok(ident.to_owned())
    }

    /// Read zero or more whitespace-separated Ninja paths up to `:` or `|`.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError::Syntax`] on invalid `$`-escapes or empty paths.
    pub(super) fn read_paths(&mut self) -> Result<Vec<String>, ParseError> {
        let mut paths = Vec::new();
        while !self.rest.is_empty() && !self.rest.starts_with([':', '|']) {
            let value = read_eval_string(&mut self.rest, EvalMode::Path, |key, out| {
                if let Some(value) = self
                    .locals
                    .and_then(|m| m.get(key))
                    .or_else(|| self.globals.get(key))
                {
                    out.push_str(value);
                }
            })
            .map_err(|message| self.error(message))?;
            if value.is_empty() {
                return Err(self.error("empty path"));
            }
            paths.push(value);
            self.rest = self.rest.trim_start_matches(' ');
        }
        Ok(paths)
    }

    /// Ensure no unparsed trailing tokens remain on the logical line.
    ///
    /// # Errors
    ///
    /// Returns [`ParseError::Syntax`] if trailing tokens remain.
    pub(super) fn finish(&self) -> Result<(), ParseError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(self.error("expected newline"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_simple_lines() {
        let content = "line1\nline2\nline3";
        let mut lexer = Lexer::new(content);
        assert_eq!(lexer.next_line(), Some("line1".to_string()));
        assert_eq!(lexer.next_line(), Some("line2".to_string()));
        assert_eq!(lexer.next_line(), Some("line3".to_string()));
        assert_eq!(lexer.next_line(), None);
    }

    #[test]
    fn test_line_continuation() {
        let content = "line1 $\ncontinued";
        let mut lexer = Lexer::new(content);
        assert_eq!(lexer.next_line(), Some("line1 continued".to_string()));
    }

    #[test]
    fn test_escaped_dollar() {
        let content = "echo $$PATH";
        let mut lexer = Lexer::new(content);
        assert_eq!(lexer.next_line(), Some("echo $$PATH".to_string()));
    }

    #[test]
    fn test_peek() {
        let content = "line1\nline2";
        let mut lexer = Lexer::new(content);
        assert_eq!(lexer.peek_line(), Some("line1"));
        assert_eq!(lexer.peek_line(), Some("line1"));
        assert_eq!(lexer.next_line(), Some("line1".to_string()));
        assert_eq!(lexer.peek_line(), Some("line2"));
    }

    #[test]
    fn path_reader_distinguishes_pipe_order_only_and_validations() {
        let globals = HashMap::new();
        let mut reader = PathReader::new("a.c|@val1 val2", 1, &globals, None);
        assert_eq!(reader.read_paths().unwrap(), vec!["a.c"]);
        assert!(!reader.eat("|"));
        assert!(!reader.eat("||"));
        assert!(reader.eat("|@"));
        assert_eq!(reader.read_paths().unwrap(), vec!["val1", "val2"]);
        assert!(reader.finish().is_ok());
    }
}
