//! Parser for Ninja 1.10 `dyndep` dynamic dependency files.

pub use crate::error::DyndepError;

use std::collections::HashMap;
use std::path::Path;

/// Dynamic dependencies and flags discovered for a build edge from a `dyndep` file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DyndepBinding {
    /// Additional implicit input paths (`| ins...` after `dyndep`).
    pub extra_implicit_inputs: Vec<String>,
    /// Additional implicit output paths (`| outs...` before `:`).
    pub extra_implicit_outputs: Vec<String>,
    /// Whether `restat = 1` was specified on this dyndep build statement.
    pub restat: bool,
}

/// Parsed Ninja 1.10 `dyndep` file.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DyndepFile {
    /// Parsed `ninja_dyndep_version` as `(major, minor)`.
    pub version: (u32, u32),
    /// Dynamic bindings keyed by output path.
    pub bindings: HashMap<String, DyndepBinding>,
}

impl DyndepFile {
    /// Look up the dynamic binding for a specific output path.
    pub fn get(&self, output: &str) -> Option<&DyndepBinding> {
        self.bindings.get(output)
    }

    /// Look up the dynamic binding matching any output produced by a build edge.
    pub fn binding_for_outputs(&self, outputs: &[&str]) -> Option<&DyndepBinding> {
        outputs.iter().find_map(|out| self.get(out))
    }
}

/// Read and parse a Ninja 1.10 `dyndep` file from disk.
///
/// # Errors
///
/// Returns [`DyndepError::Io`] if the file cannot be read, [`DyndepError::MissingVersion`]
/// if `ninja_dyndep_version` is absent, [`DyndepError::UnsupportedVersion`] if the
/// version is not `1` or `1.0`, or [`DyndepError::Syntax`] if the file contains invalid dyndep syntax.
pub fn parse_file(path: &Path) -> Result<DyndepFile, DyndepError> {
    let display = path.display().to_string();
    let content = std::fs::read_to_string(path).map_err(|source| DyndepError::Io {
        path: display.clone(),
        source,
    })?;
    parse_content_with_path(&content, &display)
}

/// Parse Ninja 1.10 `dyndep` content from an in-memory string.
///
/// # Errors
///
/// Returns [`DyndepError::MissingVersion`] if `ninja_dyndep_version` is absent,
/// [`DyndepError::UnsupportedVersion`] if the version is not `1` or `1.0`, or
/// [`DyndepError::Syntax`] if the input contains invalid dyndep syntax.
pub fn parse_content(content: &str) -> Result<DyndepFile, DyndepError> {
    parse_content_with_path(content, "<dyndep>")
}

struct DyndepLexer<'a> {
    lines: std::iter::Peekable<std::str::Lines<'a>>,
    line_number: usize,
}

impl<'a> DyndepLexer<'a> {
    fn new(content: &'a str) -> Self {
        Self {
            lines: content.lines().peekable(),
            line_number: 0,
        }
    }

    fn peek_line(&mut self) -> Option<&'a str> {
        self.lines.peek().copied()
    }

    fn next_logical_line(&mut self) -> Option<(usize, String)> {
        let mut result = self.lines.next()?.to_owned();
        self.line_number += 1;
        let start_line = self.line_number;

        // Each `$$` is a literal `$`; an unpaired trailing `$` continues onto the next line.
        while result.bytes().rev().take_while(|&b| b == b'$').count() % 2 == 1 {
            let Some(next) = self.lines.next() else {
                break;
            };
            self.line_number += 1;
            result.pop();
            result.push_str(next.trim_start_matches(' '));
        }

        Some((start_line, result))
    }
}

fn is_rule_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')
}

fn read_dyndep_path(input: &mut &str) -> Result<String, &'static str> {
    const BAD_ESCAPE: &str = "bad $-escape in dyndep file (valid escapes: $$, $ , $:)";
    let mut result = String::new();
    loop {
        let end = input
            .find(['$', ' ', '\t', ':', '|'])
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
            _ => return Err(BAD_ESCAPE),
        }
    }
    Ok(result)
}

struct DyndepPathReader<'a> {
    rest: &'a str,
    path: &'a str,
    line: usize,
}

impl<'a> DyndepPathReader<'a> {
    fn new(rest: &'a str, path: &'a str, line: usize) -> Self {
        Self {
            rest: rest.trim_start_matches([' ', '\t']),
            path,
            line,
        }
    }

    fn syntax(&self, message: impl Into<String>) -> DyndepError {
        DyndepError::Syntax {
            path: self.path.to_owned(),
            line: self.line,
            message: message.into(),
        }
    }

    fn is_empty(&self) -> bool {
        self.rest.is_empty()
    }

    fn starts_with(&self, prefix: &str) -> bool {
        self.rest.starts_with(prefix)
    }

    fn remaining(&self) -> &'a str {
        self.rest
    }

    fn skip_ws(&mut self) {
        self.rest = self.rest.trim_start_matches([' ', '\t']);
    }

    fn eat(&mut self, token: &str) -> bool {
        if token == "|" && (self.rest.starts_with("||") || self.rest.starts_with("|@")) {
            return false;
        }
        if let Some(tail) = self.rest.strip_prefix(token) {
            self.rest = tail.trim_start_matches([' ', '\t']);
            return true;
        }
        false
    }

    fn read_paths(&mut self) -> Result<Vec<String>, DyndepError> {
        let mut paths = Vec::new();
        while !self.rest.is_empty() && !self.rest.starts_with([':', '|']) {
            let value = read_dyndep_path(&mut self.rest).map_err(|msg| self.syntax(msg))?;
            if value.is_empty() {
                return Err(self.syntax("empty path in dyndep statement"));
            }
            paths.push(value);
            self.skip_ws();
        }
        Ok(paths)
    }

    fn read_rule_name(&mut self) -> Result<&'a str, DyndepError> {
        let tail = self.rest.trim_start_matches(is_rule_name_char);
        let ident = &self.rest[..self.rest.len() - tail.len()];
        if ident.is_empty() {
            return Err(self.syntax("expected rule name 'dyndep'"));
        }
        self.rest = tail.trim_start_matches([' ', '\t']);
        Ok(ident)
    }
}

fn parse_version(raw: &str, path: &str, line: usize) -> Result<(u32, u32), DyndepError> {
    let trimmed = raw.trim();
    let parsed = match trimmed.split_once('.') {
        Some((maj, min)) => match (maj.parse::<u32>(), min.parse::<u32>()) {
            (Ok(major), Ok(minor)) => Some((major, minor)),
            _ => None,
        },
        None => trimmed.parse::<u32>().ok().map(|major| (major, 0)),
    };

    match parsed {
        Some((1, 0)) => Ok((1, 0)),
        _ => Err(DyndepError::UnsupportedVersion {
            path: path.to_owned(),
            line,
            version: trimmed.to_owned(),
        }),
    }
}

fn parse_build_statement(
    rest: &str,
    path: &str,
    line_no: usize,
    lexer: &mut DyndepLexer<'_>,
) -> Result<(Vec<String>, DyndepBinding), DyndepError> {
    let mut reader = DyndepPathReader::new(rest, path, line_no);
    let explicit_outputs = reader.read_paths()?;
    if explicit_outputs.is_empty() {
        return Err(reader.syntax("expected output path in dyndep build statement"));
    }

    let extra_implicit_outputs = if reader.eat("|") {
        reader.read_paths()?
    } else {
        Vec::new()
    };

    if !reader.eat(":") {
        return Err(reader.syntax("expected ':' in dyndep build statement"));
    }

    let rule = reader.read_rule_name()?;
    if rule != "dyndep" {
        return Err(reader.syntax(format!("expected rule 'dyndep', found '{rule}'")));
    }

    if !reader.is_empty() && !reader.starts_with("|") {
        return Err(reader.syntax("explicit inputs are not allowed in dyndep files; use '|'"));
    }
    if reader.starts_with("||") {
        return Err(reader.syntax("order-only dependencies ('||') are not allowed in dyndep files"));
    }
    if reader.starts_with("|@") {
        return Err(reader.syntax("validations ('|@') are not allowed in dyndep files"));
    }

    let extra_implicit_inputs = if reader.eat("|") {
        reader.read_paths()?
    } else {
        Vec::new()
    };

    if !reader.is_empty() {
        return Err(reader.syntax(format!(
            "unexpected trailing tokens in dyndep build statement: '{}'",
            reader.remaining()
        )));
    }

    let mut restat = false;
    while let Some(peek) = lexer.peek_line() {
        if !peek.starts_with(' ') && !peek.starts_with('\t') {
            break;
        }
        let Some((bind_line_no, bind_line)) = lexer.next_logical_line() else {
            break;
        };
        let bind_trimmed = bind_line.trim();
        if bind_trimmed.is_empty() || bind_trimmed.starts_with('#') {
            continue;
        }
        let Some((key, value)) = bind_trimmed.split_once('=') else {
            return Err(DyndepError::Syntax {
                path: path.to_owned(),
                line: bind_line_no,
                message: format!("expected 'restat = ...' binding, found '{bind_trimmed}'"),
            });
        };
        let key = key.trim();
        if key != "restat" {
            return Err(DyndepError::Syntax {
                path: path.to_owned(),
                line: bind_line_no,
                message: format!("unknown dyndep binding '{key}' (only 'restat' is allowed)"),
            });
        }
        restat = matches!(value.trim(), "1" | "true");
    }

    Ok((
        explicit_outputs,
        DyndepBinding {
            extra_implicit_inputs,
            extra_implicit_outputs,
            restat,
        },
    ))
}

fn parse_content_with_path(content: &str, path: &str) -> Result<DyndepFile, DyndepError> {
    let mut lexer = DyndepLexer::new(content);
    let mut version: Option<(u32, u32)> = None;
    let mut bindings: HashMap<String, DyndepBinding> = HashMap::new();

    while let Some((line_no, line)) = lexer.next_logical_line() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            return Err(DyndepError::Syntax {
                path: path.to_owned(),
                line: line_no,
                message: "unexpected indentation in dyndep file".to_owned(),
            });
        }

        if let Some(rest) = line
            .strip_prefix("build ")
            .or_else(|| line.strip_prefix("build\t"))
        {
            if version.is_none() {
                return Err(DyndepError::MissingVersion {
                    path: path.to_owned(),
                });
            }
            let (explicit_outputs, binding) =
                parse_build_statement(rest, path, line_no, &mut lexer)?;
            for out in explicit_outputs {
                if bindings.contains_key(&out) {
                    return Err(DyndepError::Syntax {
                        path: path.to_owned(),
                        line: line_no,
                        message: format!("multiple dyndep statements for '{out}'"),
                    });
                }
                bindings.insert(out, binding.clone());
            }
        } else if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            if key == "ninja_dyndep_version" {
                if version.is_some() {
                    return Err(DyndepError::Syntax {
                        path: path.to_owned(),
                        line: line_no,
                        message: "duplicate 'ninja_dyndep_version' declaration".to_owned(),
                    });
                }
                version = Some(parse_version(value, path, line_no)?);
            } else {
                return Err(DyndepError::Syntax {
                    path: path.to_owned(),
                    line: line_no,
                    message: format!(
                        "unexpected variable '{key}' in dyndep file (only 'ninja_dyndep_version' is allowed)"
                    ),
                });
            }
        } else {
            return Err(DyndepError::Syntax {
                path: path.to_owned(),
                line: line_no,
                message: format!("unexpected line in dyndep file: '{trimmed}'"),
            });
        }
    }

    let version = version.ok_or_else(|| DyndepError::MissingVersion {
        path: path.to_owned(),
    })?;

    Ok(DyndepFile { version, bindings })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_version_1_and_1_0_with_inputs_outputs_and_restat() {
        let content = "\
# Generated dyndep file
ninja_dyndep_version = 1.0

build foo.o | foo.pcm foo.extra: dyndep | mod_a.pcm mod_b.pcm
  restat = 1

build bar.o: dyndep | mod_a.pcm
";
        let parsed = parse_content(content).unwrap();
        assert_eq!(parsed.version, (1, 0));

        let foo = parsed.get("foo.o").unwrap();
        assert_eq!(foo.extra_implicit_outputs, vec!["foo.pcm", "foo.extra"]);
        assert_eq!(foo.extra_implicit_inputs, vec!["mod_a.pcm", "mod_b.pcm"]);
        assert!(foo.restat);

        let bar = parsed.get("bar.o").unwrap();
        assert!(bar.extra_implicit_outputs.is_empty());
        assert_eq!(bar.extra_implicit_inputs, vec!["mod_a.pcm"]);
        assert!(!bar.restat);
    }

    #[test]
    fn parses_version_1_escapes_and_line_continuations() {
        let content = "\
ninja_dyndep_version = 1
build C$:/out$ dir/$$foo.o | $\n  out$ 2.pcm: dyndep | $\r\n  dir/part$\n  two.pcm a$$b.pcm
  # comment inside binding block
  restat = 1
";
        let parsed = parse_content(content).unwrap();
        assert_eq!(parsed.version, (1, 0));
        let binding = parsed.get("C:/out dir/$foo.o").unwrap();
        assert_eq!(binding.extra_implicit_outputs, vec!["out 2.pcm"]);
        assert_eq!(
            binding.extra_implicit_inputs,
            vec!["dir/parttwo.pcm", "a$b.pcm"]
        );
        assert!(binding.restat);
    }

    #[test]
    fn rejects_missing_and_unsupported_versions() {
        let missing = parse_content("build foo.o: dyndep | a.pcm\n");
        assert!(matches!(missing, Err(DyndepError::MissingVersion { .. })));

        let empty = parse_content("# only comments\n\n");
        assert!(matches!(empty, Err(DyndepError::MissingVersion { .. })));

        for bad in ["2", "2.0", "1.1", "0", "0.9", "1.0.0", "abc"] {
            let err = parse_content(&format!("ninja_dyndep_version = {bad}\n"));
            assert!(
                matches!(err, Err(DyndepError::UnsupportedVersion { .. })),
                "version '{bad}' should fail"
            );
        }
    }

    #[test]
    fn rejects_invalid_dyndep_syntax() {
        for bad in [
            "ninja_dyndep_version = 1\nbuild foo.o: cc | a.pcm\n",
            "ninja_dyndep_version = 1\nbuild foo.o: dyndep explicit.pcm\n",
            "ninja_dyndep_version = 1\nbuild foo.o: dyndep || order.pcm\n",
            "ninja_dyndep_version = 1\nbuild foo.o: dyndep |@ val.ok\n",
            "ninja_dyndep_version = 1\nbuild $var.o: dyndep\n",
            "ninja_dyndep_version = 1\nbuild foo.o: dyndep\n  unknown = 1\n",
            "ninja_dyndep_version = 1\nother_var = 42\n",
            "ninja_dyndep_version = 1\nbuild foo.o: dyndep\nbuild foo.o: dyndep | b.pcm\n",
        ] {
            assert!(
                matches!(parse_content(bad), Err(DyndepError::Syntax { .. })),
                "expected syntax error for:\n{bad}"
            );
        }
    }

    #[test]
    fn parse_file_roundtrip_missing_file_and_multi_output_lookup() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.dd");
        assert!(matches!(parse_file(&missing), Err(DyndepError::Io { .. })));

        let dd_path = dir.path().join("mod.dd");
        std::fs::write(
            &dd_path,
            "ninja_dyndep_version = 1\nbuild a.o | a.pcm: dyndep | b.pcm\n  restat = 1\n",
        )
        .unwrap();
        let parsed = parse_file(&dd_path).unwrap();
        let binding = parsed.binding_for_outputs(&["other.o", "a.o"]).unwrap();
        assert_eq!(binding.extra_implicit_outputs, vec!["a.pcm"]);
        assert_eq!(binding.extra_implicit_inputs, vec!["b.pcm"]);
        assert!(binding.restat);
    }
}
