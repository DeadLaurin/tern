//! POSIX-shell aware command analysis.
//!
//! Ported from `internal/permission/shellparse.go`. The Go implementation used
//! `mvdan.cc/sh/v3/syntax` for parsing; this module implements the POSIX shell
//! subset Tern needs so that quoting, escapes, command substitutions, process
//! substitutions, pipelines and wrapper commands cannot hide additional
//! commands from inspection.
//!
//! The analysis records every simple command in a command string (including
//! commands nested inside substitutions), the redirects it performs, and a few
//! structural flags (background jobs, function declarations, "is this exactly
//! one simple command?") that the read-only allowlist relies on.

use thiserror::Error;

/// Maximum nesting depth for command and process substitutions.
const MAX_SUBSTITUTION_DEPTH: usize = 8;

/// Errors produced while lexing or parsing a shell command.
///
/// A parse error never means "safe": callers that need a hard answer (the
/// read-only allowlist, allow rules) must fail closed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ShellError {
    /// A quote or substitution was opened but never closed.
    #[error("unterminated {what}")]
    Unterminated {
        /// Human readable description of what was left open.
        what: &'static str,
    },
    /// A redirection operator was not followed by a target word.
    #[error("missing target for redirection {operator:?}")]
    MissingRedirectTarget {
        /// The redirection operator.
        operator: String,
    },
}

/// One fragment of a shell word.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WordPart {
    /// Literal text (unquoted, or produced by quotes/escapes).
    Literal(String),
    /// `$name`
    Param(String),
    /// `${name}`
    ParamBraced(String),
    /// `$(...)`
    CommandSubstitution,
    /// `` `...` ``
    Backquoted,
    /// `$((...))`
    Arithmetic,
    /// `<(...)` (`input`) or `>(...)`.
    ProcessSubstitution {
        /// True for `<(...)`.
        input: bool,
    },
    /// `{a,b}` / `{1..5}`
    Brace(Vec<Word>),
}

/// A shell word: a sequence of literal and expansion parts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Word {
    parts: Vec<WordPart>,
}

impl Word {
    /// Renders the word with quoting removed, matching the Go port's
    /// `wordText` behaviour: expansions are rendered in canonical form
    /// (`$(...)`, `${name}`, `$((...))`, `<(...)`, ...).
    pub fn text(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            match part {
                WordPart::Literal(s) => out.push_str(s),
                WordPart::Param(name) => {
                    out.push('$');
                    out.push_str(name);
                }
                WordPart::ParamBraced(name) => {
                    out.push_str("${");
                    out.push_str(name);
                    out.push('}');
                }
                WordPart::CommandSubstitution => out.push_str("$(...)"),
                WordPart::Backquoted => out.push_str("`...`"),
                WordPart::Arithmetic => out.push_str("$((...))"),
                WordPart::ProcessSubstitution { input } => {
                    out.push_str(if *input { "<(...)" } else { ">(...)" });
                }
                WordPart::Brace(elements) => {
                    let rendered: Vec<String> = elements.iter().map(Word::text).collect();
                    out.push_str(&rendered.join(","));
                }
            }
        }
        out
    }

    /// Reports whether every part is literal (no expansions at all).
    pub fn is_literal(&self) -> bool {
        self.parts
            .iter()
            .all(|part| matches!(part, WordPart::Literal(_)))
    }
}

/// A word inside a simple command, rendered once at parse time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellWord {
    /// Quoting-removed text.
    pub text: String,
    /// Whether the word contained no expansions.
    pub literal: bool,
}

impl ShellWord {
    fn from_word(word: &Word) -> Self {
        Self {
            text: word.text(),
            literal: word.is_literal(),
        }
    }
}

/// One simple command (`CallExpr` in the Go port), e.g. `FOO=1 git status`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimpleCommand {
    /// Leading `NAME=value` assignments, rendered as `NAME=value`.
    pub assigns: Vec<String>,
    /// Command words with quoting removed.
    pub args: Vec<ShellWord>,
}

impl SimpleCommand {
    /// Renders assignments followed by words, whitespace collapsed.
    pub fn text(&self) -> String {
        let mut parts: Vec<String> = Vec::with_capacity(self.assigns.len() + self.args.len());
        parts.extend(self.assigns.iter().cloned());
        parts.extend(self.args.iter().map(|arg| arg.text.clone()));
        collapse_spaces(&parts.join(" "))
    }

    /// The command words without assignments.
    pub fn arg_texts(&self) -> Vec<String> {
        self.args.iter().map(|arg| arg.text.clone()).collect()
    }

    /// Reports whether the command has no assignments and only literal words.
    pub fn all_literal(&self) -> bool {
        self.assigns.is_empty() && self.args.iter().all(|arg| arg.literal)
    }
}

/// Result of analysing a shell command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShellAnalysis {
    /// Every simple command found, including nested substitutions.
    pub commands: Vec<SimpleCommand>,
    /// Redirections, rendered as `"> file"` (plus the `"> file"` alias for
    /// output redirections used by the built-in deny rules).
    pub redirects: Vec<String>,
    /// Whether any redirection appears anywhere in the command.
    pub has_redir: bool,
    /// Whether the command starts any background job (`&`).
    pub has_background: bool,
    /// Whether the command declares a shell function.
    pub has_func: bool,
    /// Whether the whole command is exactly one plain simple command.
    pub single_simple: bool,
}

/// Collapses runs of whitespace into single spaces and trims both ends.
pub fn collapse_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Reports whether `name=value` has a valid shell assignment prefix.
pub fn is_assignment(s: &str) -> bool {
    let Some(eq) = s.find('=') else {
        return false;
    };
    if eq == 0 {
        return false;
    }
    let name = &s[..eq];
    if name.contains('/') || name.contains('\\') {
        return false;
    }
    for (i, c) in name.chars().enumerate() {
        let ok = c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit());
        if !ok {
            return false;
        }
    }
    true
}

/// Splits a command into independently executed segments.
///
/// This is the legacy fallback used when a command cannot be parsed. It does
/// not understand quoting, so it is only used for deny matching (where a false
/// positive is the safe direction).
pub fn shell_segments(command: &str) -> Vec<String> {
    let chars: Vec<char> = command.chars().collect();
    let mut rewritten = String::with_capacity(command.len());
    let mut i = 0;
    while i < chars.len() {
        let two = if i + 1 < chars.len() {
            Some((chars[i], chars[i + 1]))
        } else {
            None
        };
        match two {
            Some(('&', '&')) | Some(('|', '|')) => {
                rewritten.push('\u{0}');
                i += 2;
            }
            _ => {
                if matches!(chars[i], ';' | '|' | '\n' | '\r') {
                    rewritten.push('\u{0}');
                } else {
                    rewritten.push(chars[i]);
                }
                i += 1;
            }
        }
    }

    rewritten
        .split('\u{0}')
        .map(|part| {
            let trimmed = part.trim();
            let trimmed = trimmed.trim_start_matches(['(', '{']);
            trimmed.trim_end_matches(')').to_string()
        })
        .filter(|part| !part.is_empty())
        .collect()
}

// --- lexer -----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(Word),
    Operator(&'static str),
}

/// Operators, longest first so that the first match wins.
const OPERATORS: &[&str] = &[
    "&&", "&>>", "&>", "||", "|&", ";;", "<<<", "<<-", "<<", ">>", ">|", "<>", "<&", ">&", "|",
    ";", "&", "<", ">", "(", ")",
];

fn is_redirect_operator(op: &str) -> bool {
    matches!(
        op,
        ">" | ">>" | ">|" | "<>" | "<" | "&>" | "&>>" | "<<" | "<<-" | "<<<" | "<&" | ">&"
    )
}

fn is_word_delimiter(c: char) -> bool {
    c.is_whitespace() || matches!(c, ';' | '&' | '|' | '<' | '>' | '(' | ')')
}

fn flush_part(parts: &mut Vec<WordPart>, lit: &mut String) {
    if !lit.is_empty() {
        parts.push(WordPart::Literal(std::mem::take(lit)));
    }
}

struct Lexer {
    chars: Vec<char>,
    pos: usize,
    /// Inner sources of command/process substitutions and backquotes, in
    /// source order, for recursive analysis after parsing.
    nested: Vec<String>,
}

impl Lexer {
    fn new(src: &str) -> Self {
        Self {
            chars: src.chars().collect(),
            pos: 0,
            nested: Vec::new(),
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<char> {
        self.chars.get(self.pos + offset).copied()
    }

    fn starts_with(&self, s: &str) -> bool {
        s.chars()
            .enumerate()
            .all(|(offset, c)| self.chars.get(self.pos + offset) == Some(&c))
    }

    fn skip_blanks(&mut self) {
        loop {
            match self.peek() {
                Some(' ') | Some('\t') | Some('\r') => self.pos += 1,
                Some('\\') if self.peek_at(1) == Some('\n') => self.pos += 2,
                _ => break,
            }
        }
    }

    fn skip_comment(&mut self) {
        while let Some(c) = self.peek() {
            if c == '\n' {
                break;
            }
            self.pos += 1;
        }
    }

    fn match_operator(&mut self) -> Option<&'static str> {
        for op in OPERATORS {
            if self.starts_with(op) {
                self.pos += op.chars().count();
                return Some(op);
            }
        }
        None
    }

    /// `{` and `}` are reserved words only when they stand alone.
    fn brace_is_operator(&self) -> bool {
        match self.peek_at(1) {
            None => true,
            Some(c) => is_word_delimiter(c),
        }
    }

    fn bang_is_operator(&self) -> bool {
        match self.peek_at(1) {
            None => true,
            Some(c) => is_word_delimiter(c),
        }
    }

    fn run(&mut self) -> Result<Vec<Token>, ShellError> {
        let mut tokens = Vec::new();
        loop {
            self.skip_blanks();
            let Some(c) = self.peek() else { break };
            match c {
                '\n' => {
                    self.pos += 1;
                    tokens.push(Token::Operator("\n"));
                }
                '#' => self.skip_comment(),
                '<' | '>' if self.peek_at(1) == Some('(') => {
                    let word = self.lex_word()?;
                    tokens.push(Token::Word(word));
                }
                '{' if self.brace_is_operator() => {
                    self.pos += 1;
                    tokens.push(Token::Operator("{"));
                }
                '}' if self.brace_is_operator() => {
                    self.pos += 1;
                    tokens.push(Token::Operator("}"));
                }
                '!' if self.bang_is_operator() => {
                    self.pos += 1;
                    tokens.push(Token::Operator("!"));
                }
                _ => {
                    let start = self.pos;
                    if let Some(op) = self.match_operator() {
                        tokens.push(Token::Operator(op));
                    } else {
                        let word = self.lex_word()?;
                        // A bare number directly in front of a redirection is
                        // a file-descriptor prefix, not an argument.
                        let is_fd = !word.text().is_empty()
                            && word.text().chars().all(|ch| ch.is_ascii_digit())
                            && matches!(self.peek(), Some('<') | Some('>'));
                        if !is_fd {
                            tokens.push(Token::Word(word));
                        }
                    }
                    if self.pos == start {
                        // Never spin on input the lexer cannot consume.
                        self.pos += 1;
                    }
                }
            }
        }
        Ok(tokens)
    }

    fn lex_word(&mut self) -> Result<Word, ShellError> {
        self.lex_word_body(true)
    }

    fn lex_word_body(&mut self, stop_at_delimiters: bool) -> Result<Word, ShellError> {
        let mut parts: Vec<WordPart> = Vec::new();
        let mut lit = String::new();
        while let Some(c) = self.peek() {
            // `<(` and `>(` start process substitutions, so they must not be
            // treated as redirection operators.
            let starts_process_substitution =
                matches!(c, '<' | '>') && self.peek_at(1) == Some('(');
            if stop_at_delimiters && is_word_delimiter(c) && !starts_process_substitution {
                break;
            }
            match c {
                '\\' => {
                    self.pos += 1;
                    match self.peek() {
                        None => lit.push('\\'),
                        Some('\n') => self.pos += 1,
                        Some(ch) => {
                            lit.push(ch);
                            self.pos += 1;
                        }
                    }
                }
                '\'' => {
                    flush_part(&mut parts, &mut lit);
                    parts.push(WordPart::Literal(self.lex_single_quoted()?));
                }
                '"' => {
                    flush_part(&mut parts, &mut lit);
                    parts.extend(self.lex_double_quoted()?);
                }
                '$' => {
                    flush_part(&mut parts, &mut lit);
                    if let Some(part) = self.lex_dollar()? {
                        parts.push(part);
                    }
                }
                '`' => {
                    flush_part(&mut parts, &mut lit);
                    parts.push(self.lex_backquote()?);
                }
                '<' | '>' if self.peek_at(1) == Some('(') => {
                    flush_part(&mut parts, &mut lit);
                    parts.push(self.lex_process_substitution()?);
                }
                '{' => match self.try_brace_expansion()? {
                    Some(elements) => {
                        flush_part(&mut parts, &mut lit);
                        parts.push(WordPart::Brace(elements));
                    }
                    None => {
                        lit.push('{');
                        self.pos += 1;
                    }
                },
                _ => {
                    lit.push(c);
                    self.pos += 1;
                }
            }
        }
        flush_part(&mut parts, &mut lit);
        if parts.is_empty() {
            parts.push(WordPart::Literal(String::new()));
        }
        Ok(Word { parts })
    }

    fn lex_single_quoted(&mut self) -> Result<String, ShellError> {
        self.pos += 1;
        let mut out = String::new();
        loop {
            match self.peek() {
                None => {
                    return Err(ShellError::Unterminated {
                        what: "single quote",
                    });
                }
                Some('\'') => {
                    self.pos += 1;
                    return Ok(out);
                }
                Some(c) => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    fn lex_double_quoted(&mut self) -> Result<Vec<WordPart>, ShellError> {
        self.pos += 1;
        let mut parts: Vec<WordPart> = Vec::new();
        let mut lit = String::new();
        loop {
            match self.peek() {
                None => {
                    return Err(ShellError::Unterminated {
                        what: "double quote",
                    });
                }
                Some('"') => {
                    self.pos += 1;
                    break;
                }
                Some('\\') => match self.peek_at(1) {
                    None => {
                        lit.push('\\');
                        self.pos += 1;
                    }
                    Some('\n') => self.pos += 2,
                    Some(c @ ('$' | '`' | '"' | '\\')) => {
                        lit.push(c);
                        self.pos += 2;
                    }
                    Some(_) => {
                        lit.push('\\');
                        self.pos += 1;
                    }
                },
                Some('$') => {
                    flush_part(&mut parts, &mut lit);
                    if let Some(part) = self.lex_dollar()? {
                        parts.push(part);
                    }
                }
                Some('`') => {
                    flush_part(&mut parts, &mut lit);
                    parts.push(self.lex_backquote()?);
                }
                Some(c) => {
                    lit.push(c);
                    self.pos += 1;
                }
            }
        }
        flush_part(&mut parts, &mut lit);
        if parts.is_empty() {
            parts.push(WordPart::Literal(String::new()));
        }
        Ok(parts)
    }

    fn lex_dollar(&mut self) -> Result<Option<WordPart>, ShellError> {
        match self.peek_at(1) {
            None => {
                self.pos += 1;
                Ok(Some(WordPart::Literal("$".to_string())))
            }
            Some('(') => {
                if self.peek_at(2) == Some('(') {
                    self.pos += 3;
                    let source = self.scan_parens(2)?;
                    // Arithmetic expansion still evaluates nested command
                    // substitutions: `$(( $(cmd) ))` runs `cmd`.
                    if source.contains("$(") || source.contains('`') {
                        self.nested.push(source);
                    }
                    Ok(Some(WordPart::Arithmetic))
                } else {
                    self.pos += 2;
                    let source = self.scan_parens(1)?;
                    self.nested.push(source);
                    Ok(Some(WordPart::CommandSubstitution))
                }
            }
            Some('{') => {
                self.pos += 2;
                let name = self.scan_braced_param()?;
                Ok(Some(WordPart::ParamBraced(name)))
            }
            Some(c) if c.is_ascii_alphabetic() || c == '_' => {
                self.pos += 1;
                Ok(Some(WordPart::Param(self.scan_name())))
            }
            Some(c)
                if c.is_ascii_digit() || matches!(c, '@' | '#' | '?' | '$' | '!' | '*' | '-') =>
            {
                self.pos += 2;
                Ok(Some(WordPart::Param(c.to_string())))
            }
            Some(_) => {
                self.pos += 1;
                Ok(Some(WordPart::Literal("$".to_string())))
            }
        }
    }

    fn scan_name(&mut self) -> String {
        let mut out = String::new();
        while let Some(c) = self.peek() {
            if c.is_ascii_alphanumeric() || c == '_' {
                out.push(c);
                self.pos += 1;
            } else {
                break;
            }
        }
        out
    }

    fn scan_braced_param(&mut self) -> Result<String, ShellError> {
        let mut raw = String::new();
        let mut depth = 1usize;
        loop {
            match self.peek() {
                None => {
                    return Err(ShellError::Unterminated {
                        what: "parameter expansion",
                    });
                }
                Some('}') => {
                    self.pos += 1;
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    raw.push('}');
                }
                Some('{') => {
                    self.pos += 1;
                    depth += 1;
                    raw.push('{');
                }
                Some('$') => match self.peek_at(1) {
                    // `${x:-$(cmd)}` and `${x:-${y:-$(cmd)}}` must not hide
                    // command substitutions from recursive analysis.
                    Some('(') | Some('{') => {
                        let _ = self.lex_dollar()?;
                    }
                    _ => {
                        self.pos += 1;
                        raw.push('$');
                    }
                },
                Some('`') => {
                    // `${x:-`cmd`}` runs `cmd`.
                    let _ = self.lex_backquote()?;
                }
                Some('\\') => {
                    self.pos += 1;
                    if let Some(c) = self.peek() {
                        self.pos += 1;
                        raw.push(c);
                    }
                }
                Some(c) => {
                    self.pos += 1;
                    raw.push(c);
                }
            }
        }
        let name: String = raw
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if name.is_empty() {
            Ok(raw.chars().next().map(String::from).unwrap_or_default())
        } else {
            Ok(name)
        }
    }

    fn lex_backquote(&mut self) -> Result<WordPart, ShellError> {
        self.pos += 1;
        let mut source = String::new();
        loop {
            match self.peek() {
                None => {
                    return Err(ShellError::Unterminated { what: "backquote" });
                }
                Some('`') => {
                    self.pos += 1;
                    break;
                }
                Some('\\') => match self.peek_at(1) {
                    Some(c @ ('$' | '`' | '\\')) => {
                        source.push(c);
                        self.pos += 2;
                    }
                    _ => {
                        source.push('\\');
                        self.pos += 1;
                    }
                },
                Some(c) => {
                    source.push(c);
                    self.pos += 1;
                }
            }
        }
        self.nested.push(source);
        Ok(WordPart::Backquoted)
    }

    fn lex_process_substitution(&mut self) -> Result<WordPart, ShellError> {
        let input = self.peek() == Some('<');
        self.pos += 2;
        let source = self.scan_parens(1)?;
        self.nested.push(source);
        Ok(WordPart::ProcessSubstitution { input })
    }

    /// Copies a quoted region verbatim, honouring backslash escapes in
    /// double quotes and backquotes. `self.pos` is on the opening quote.
    fn copy_quoted(&mut self, quote: char, out: &mut String) -> Result<(), ShellError> {
        out.push(quote);
        self.pos += 1;
        loop {
            match self.peek() {
                None => {
                    return Err(ShellError::Unterminated {
                        what: if quote == '"' {
                            "double quote"
                        } else {
                            "quote"
                        },
                    });
                }
                Some(c) if c == quote => {
                    out.push(c);
                    self.pos += 1;
                    return Ok(());
                }
                Some('\\') if quote != '\'' => {
                    out.push('\\');
                    self.pos += 1;
                    if let Some(c) = self.peek() {
                        out.push(c);
                        self.pos += 1;
                    }
                }
                Some(c) => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    /// Scans to the `)` closing `depth` open parentheses, returning the raw
    /// inner source. `self.pos` must be just past the outermost `(`.
    fn scan_parens(&mut self, mut depth: usize) -> Result<String, ShellError> {
        let mut out = String::new();
        loop {
            let Some(c) = self.peek() else {
                return Err(ShellError::Unterminated {
                    what: "parenthesis",
                });
            };
            match c {
                '(' => {
                    depth += 1;
                    out.push(c);
                    self.pos += 1;
                }
                ')' => {
                    depth -= 1;
                    self.pos += 1;
                    if depth == 0 {
                        return Ok(out);
                    }
                    out.push(c);
                }
                '\\' => {
                    out.push('\\');
                    self.pos += 1;
                    if let Some(next) = self.peek() {
                        out.push(next);
                        self.pos += 1;
                    }
                }
                '\'' | '"' | '`' => {
                    self.copy_quoted(c, &mut out)?;
                }
                _ => {
                    out.push(c);
                    self.pos += 1;
                }
            }
        }
    }

    /// Finds the `}` matching the `{` at `start`.
    fn find_matching_brace(&self, start: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut index = start;
        let mut quote: Option<char> = None;
        while index < self.chars.len() {
            let c = self.chars[index];
            match quote {
                Some(q) => {
                    if c == '\\' && q == '"' {
                        index += 1;
                    } else if c == q {
                        quote = None;
                    }
                }
                None => match c {
                    '\\' => index += 1,
                    '\'' | '"' => quote = Some(c),
                    '{' => depth += 1,
                    '}' => {
                        if depth == 0 {
                            return None;
                        }
                        depth -= 1;
                        if depth == 0 {
                            return Some(index);
                        }
                    }
                    _ => {}
                },
            }
            index += 1;
        }
        None
    }

    fn try_brace_expansion(&mut self) -> Result<Option<Vec<Word>>, ShellError> {
        let Some(end) = self.find_matching_brace(self.pos) else {
            return Ok(None);
        };
        let inner: String = self.chars[self.pos + 1..end].iter().collect();
        let elements = split_top_level(&inner, ',');
        if elements.len() < 2 && !inner.contains("..") {
            return Ok(None);
        }
        let mut words = Vec::with_capacity(elements.len());
        for element in elements {
            let mut sub = Lexer::new(&element);
            let word = sub.lex_word_body(false)?;
            self.nested.append(&mut sub.nested);
            words.push(word);
        }
        self.pos = end + 1;
        Ok(Some(words))
    }
}

/// Splits `s` on `sep` at brace depth zero, outside quotes.
fn split_top_level(s: &str, sep: char) -> Vec<String> {
    let chars: Vec<char> = s.chars().collect();
    let mut out = Vec::new();
    let mut current = String::new();
    let mut depth: i32 = 0;
    let mut quote: Option<char> = None;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        match quote {
            Some(q) => {
                current.push(c);
                if c == '\\' && q == '"' && index + 1 < chars.len() {
                    index += 1;
                    current.push(chars[index]);
                } else if c == q {
                    quote = None;
                }
            }
            None => match c {
                '\\' => {
                    current.push(c);
                    if index + 1 < chars.len() {
                        index += 1;
                        current.push(chars[index]);
                    }
                }
                '\'' | '"' => {
                    quote = Some(c);
                    current.push(c);
                }
                '{' => {
                    depth += 1;
                    current.push(c);
                }
                '}' => {
                    depth -= 1;
                    current.push(c);
                }
                c if c == sep && depth == 0 => out.push(std::mem::take(&mut current)),
                _ => current.push(c),
            },
        }
        index += 1;
    }
    out.push(current);
    out
}

// --- parser ----------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum StmtKind {
    #[default]
    Empty,
    Simple,
    Compound,
    Function,
}

#[derive(Debug, Clone, Copy, Default)]
struct StmtInfo {
    kind: StmtKind,
    background: bool,
    negated: bool,
    redirects: usize,
}

const KEYWORDS: &[&str] = &[
    "if", "then", "elif", "else", "fi", "while", "until", "do", "done", "for", "in", "case",
    "esac", "select", "function", "time", "coproc",
];

fn keyword_of(word: &Word) -> Option<&'static str> {
    if !word.is_literal() {
        return None;
    }
    let text = word.text();
    KEYWORDS.iter().copied().find(|kw| *kw == text)
}

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    analysis: ShellAnalysis,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self {
            tokens,
            pos: 0,
            analysis: ShellAnalysis::default(),
        }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&Token> {
        self.tokens.get(self.pos + offset)
    }

    fn bump(&mut self) {
        self.pos += 1;
    }

    fn at_operator(&self, op: &str) -> bool {
        matches!(self.peek(), Some(Token::Operator(found)) if *found == op)
    }

    fn parse(mut self) -> Result<ShellAnalysis, ShellError> {
        let statements = self.parse_list(None)?;
        self.analysis.single_simple = statements.len() == 1
            && statements[0].kind == StmtKind::Simple
            && !statements[0].negated
            && !statements[0].background
            && statements[0].redirects == 0;
        Ok(self.analysis)
    }

    fn parse_list(&mut self, closer: Option<&'static str>) -> Result<Vec<StmtInfo>, ShellError> {
        let mut statements = Vec::new();
        loop {
            while matches!(
                self.peek(),
                Some(Token::Operator(";"))
                    | Some(Token::Operator("\n"))
                    | Some(Token::Operator(";;"))
            ) {
                self.bump();
            }

            if self.peek().is_none() {
                break;
            }
            let mut is_closer = false;
            if let (Some(Token::Operator(op)), Some(expected)) = (self.peek(), closer) {
                is_closer = *op == expected;
            }
            if is_closer {
                break;
            }
            if matches!(
                self.peek(),
                Some(Token::Operator(")")) | Some(Token::Operator("}"))
            ) {
                // Unbalanced closer: skip it and keep scanning so that later
                // commands are still inspected.
                self.bump();
                continue;
            }

            let before = self.pos;
            let mut info = self.parse_and_or()?;
            if self.pos == before {
                self.bump();
                continue;
            }
            if self.at_operator("&") {
                info.background = true;
                self.analysis.has_background = true;
                self.bump();
            }
            if info.kind != StmtKind::Empty {
                statements.push(info);
            }
        }
        Ok(statements)
    }

    fn parse_and_or(&mut self) -> Result<StmtInfo, ShellError> {
        let mut info = self.parse_pipeline()?;
        while self.at_operator("&&") || self.at_operator("||") {
            self.bump();
            self.parse_pipeline()?;
            info.kind = StmtKind::Compound;
        }
        Ok(info)
    }

    fn parse_pipeline(&mut self) -> Result<StmtInfo, ShellError> {
        let mut negated = false;
        while self.at_operator("!") {
            negated = true;
            self.bump();
        }
        let mut info = self.parse_command()?;
        let mut piped = false;
        while self.at_operator("|") || self.at_operator("|&") {
            self.bump();
            self.parse_command()?;
            piped = true;
        }
        if negated {
            info.negated = true;
        }
        if piped {
            info.kind = StmtKind::Compound;
        }
        Ok(info)
    }

    fn parse_command(&mut self) -> Result<StmtInfo, ShellError> {
        match self.peek() {
            None => Ok(StmtInfo::default()),
            Some(Token::Operator(op)) => {
                if is_redirect_operator(op) {
                    self.parse_simple_command()
                } else if *op == "(" || *op == "{" {
                    let closer = if *op == "(" { ")" } else { "}" };
                    self.bump();
                    self.parse_list(Some(closer))?;
                    if self.at_operator(closer) {
                        self.bump();
                    }
                    Ok(StmtInfo {
                        kind: StmtKind::Compound,
                        ..StmtInfo::default()
                    })
                } else {
                    Ok(StmtInfo::default())
                }
            }
            Some(Token::Word(word)) => match keyword_of(word) {
                Some(keyword) => self.parse_keyword(keyword),
                None => self.parse_simple_command(),
            },
        }
    }

    fn parse_keyword(&mut self, keyword: &'static str) -> Result<StmtInfo, ShellError> {
        self.bump();
        match keyword {
            "function" => {
                if matches!(self.peek(), Some(Token::Word(_))) {
                    self.bump();
                }
                if self.at_operator("(") {
                    self.bump();
                    if self.at_operator(")") {
                        self.bump();
                    }
                }
                self.analysis.has_func = true;
                let mut info = self.parse_command()?;
                info.kind = StmtKind::Function;
                Ok(info)
            }
            "coproc" => self.parse_command(),
            "for" | "select" => {
                while matches!(self.peek(), Some(Token::Word(_))) {
                    self.bump();
                }
                Ok(StmtInfo {
                    kind: StmtKind::Compound,
                    ..StmtInfo::default()
                })
            }
            "case" => Ok(StmtInfo {
                kind: StmtKind::Compound,
                ..StmtInfo::default()
            }),
            _ => Ok(StmtInfo::default()),
        }
    }

    fn parse_simple_command(&mut self) -> Result<StmtInfo, ShellError> {
        // `name() { ... }` function definition.
        if let Some(Token::Word(word)) = self.peek() {
            let is_function = matches!(self.peek_at(1), Some(Token::Operator("(")))
                && matches!(self.peek_at(2), Some(Token::Operator(")")));
            if is_function && word.is_literal() {
                self.pos += 3;
                self.analysis.has_func = true;
                self.parse_command()?;
                return Ok(StmtInfo {
                    kind: StmtKind::Function,
                    ..StmtInfo::default()
                });
            }
        }

        let mut assigns: Vec<String> = Vec::new();
        let mut args: Vec<ShellWord> = Vec::new();
        let mut redirects = 0usize;
        let mut saw_token = false;

        loop {
            match self.peek() {
                Some(Token::Word(word)) => {
                    let rendered = word.text();
                    if args.is_empty() && assigns.is_empty() && is_assignment(&rendered) {
                        assigns.push(rendered);
                    } else {
                        args.push(ShellWord::from_word(word));
                    }
                    self.bump();
                    saw_token = true;
                }
                Some(Token::Operator(op)) if is_redirect_operator(op) => {
                    self.parse_redirect()?;
                    redirects += 1;
                    saw_token = true;
                }
                _ => break,
            }
        }

        if saw_token {
            self.analysis.commands.push(SimpleCommand { assigns, args });
        }

        Ok(StmtInfo {
            kind: StmtKind::Simple,
            redirects,
            ..StmtInfo::default()
        })
    }

    fn parse_redirect(&mut self) -> Result<(), ShellError> {
        let Some(Token::Operator(op)) = self.peek() else {
            return Ok(());
        };
        let op = *op;
        self.bump();
        let target = match self.peek() {
            Some(Token::Word(word)) => {
                let text = word.text();
                self.bump();
                text
            }
            _ => {
                return Err(ShellError::MissingRedirectTarget {
                    operator: op.to_string(),
                });
            }
        };
        self.analysis.has_redir = true;
        self.analysis
            .redirects
            .push(collapse_spaces(&format!("{op} {target}")));
        if matches!(op, ">" | ">>" | ">|" | "<>" | "&>" | "&>>") {
            // Built-in deny rules use a plain "> /dev/..." form for any
            // output redirection.
            self.analysis
                .redirects
                .push(collapse_spaces(&format!("> {target}")));
        }
        Ok(())
    }
}

/// Parses `command` and collects every simple command in it, including nested
/// substitutions.
pub fn analyze_shell(command: &str) -> Result<ShellAnalysis, ShellError> {
    analyze_depth(command, 0)
}

fn analyze_depth(command: &str, depth: usize) -> Result<ShellAnalysis, ShellError> {
    let mut lexer = Lexer::new(command);
    let tokens = lexer.run()?;
    let nested = lexer.nested;
    let analysis = Parser::new(tokens).parse()?;

    if depth >= MAX_SUBSTITUTION_DEPTH {
        return Ok(analysis);
    }

    let mut merged = analysis;
    for source in nested {
        let sub = analyze_depth(&source, depth + 1)?;
        merged.commands.extend(sub.commands);
        merged.redirects.extend(sub.redirects);
        merged.has_redir |= sub.has_redir;
        merged.has_background |= sub.has_background;
        merged.has_func |= sub.has_func;
    }
    Ok(merged)
}

/// Renders every executable command found in `command`, including commands
/// nested in substitutions and in wrapper commands such as `sh -c`, `eval`,
/// `xargs` and `find -exec`.
///
/// Parse failures fall back to the legacy separator split so that malformed but
/// destructive commands are still denied.
pub fn command_texts_for_deny(command: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen_text: Vec<String> = Vec::new();
    let mut seen_command: Vec<String> = Vec::new();
    scan_for_deny(command, 0, &mut out, &mut seen_text, &mut seen_command);
    out
}

fn push_unique(out: &mut Vec<String>, seen: &mut Vec<String>, text: &str) {
    let text = collapse_spaces(text);
    if text.is_empty() || seen.contains(&text) {
        return;
    }
    seen.push(text.clone());
    out.push(text);
}

fn scan_for_deny(
    command: &str,
    depth: usize,
    out: &mut Vec<String>,
    seen_text: &mut Vec<String>,
    seen_command: &mut Vec<String>,
) {
    if depth > MAX_SUBSTITUTION_DEPTH {
        return;
    }
    let key = collapse_spaces(command);
    if key.is_empty() || seen_command.contains(&key) {
        return;
    }
    seen_command.push(key);

    let analysis = match analyze_shell(command) {
        Ok(analysis) => analysis,
        Err(_) => {
            for segment in shell_segments(command) {
                push_unique(out, seen_text, &segment);
            }
            return;
        }
    };

    for simple in &analysis.commands {
        let text = simple.text();
        push_unique(out, seen_text, &text);
        let stripped = strip_command_prefixes(&text);
        if stripped != text {
            push_unique(out, seen_text, &stripped);
        }
        for payload in wrapper_payloads(simple) {
            scan_for_deny(&payload, depth + 1, out, seen_text, seen_command);
        }
    }
    for redirect in &analysis.redirects {
        push_unique(out, seen_text, redirect);
    }
}

/// Returns every simple command that would actually execute, including wrapper
/// payloads.
///
/// Fails closed (`None`) when any word is not fully literal, when the command
/// contains a redirection or background job, or when a nested payload cannot be
/// parsed.
pub fn allow_command_texts(command: &str) -> Option<Vec<String>> {
    allow_command_texts_depth(command, 0)
}

fn allow_command_texts_depth(command: &str, depth: usize) -> Option<Vec<String>> {
    if depth > MAX_SUBSTITUTION_DEPTH {
        return None;
    }
    let analysis = analyze_shell(command).ok()?;
    if analysis.has_redir || analysis.has_background || analysis.commands.is_empty() {
        return None;
    }

    let mut out = Vec::new();
    for simple in &analysis.commands {
        if !simple.all_literal() || simple.args.is_empty() {
            return None;
        }
        out.push(simple.text());
    }
    for simple in &analysis.commands {
        for payload in wrapper_payloads(simple) {
            out.extend(allow_command_texts_depth(&payload, depth + 1)?);
        }
    }
    Some(out)
}

/// Returns shell code embedded in a command that the parser cannot see
/// directly, such as `sh -c '...'`, `eval '...'`, `xargs rm` or
/// `find -exec rm {} \;`.
pub fn wrapper_payloads(command: &SimpleCommand) -> Vec<String> {
    if command.args.is_empty() || !command.args.iter().all(|arg| arg.literal) {
        // A dynamic wrapper payload cannot be inspected; callers that must
        // fail closed reject non-literal words on their own.
        return Vec::new();
    }
    wrapper_payloads_args(&command.arg_texts(), 0)
}

fn wrapper_payloads_args(args: &[String], depth: usize) -> Vec<String> {
    if depth > MAX_SUBSTITUTION_DEPTH || args.is_empty() {
        return Vec::new();
    }
    match base_name(&args[0]) {
        "sh" | "bash" | "dash" | "zsh" | "ksh" | "ash" | "mksh" | "posh" | "csh" | "tcsh"
        | "fish" => shell_payloads(&args[1..]),
        "busybox" => {
            if args.len() > 1 {
                if is_shell_name(base_name(&args[1])) {
                    let mut out = shell_payloads(&args[2..]);
                    out.push(args[1..].join(" "));
                    out
                } else {
                    vec![args[1..].join(" ")]
                }
            } else {
                Vec::new()
            }
        }
        "eval" => {
            if args.len() > 1 {
                vec![args[1..].join(" ")]
            } else {
                Vec::new()
            }
        }
        "xargs" => match xargs_payload(&args[1..]) {
            Some(payload) => vec![payload],
            None => Vec::new(),
        },
        "find" => find_exec_payloads(&args[1..]),
        "env" => {
            let mut out = env_split_payloads(&args[1..]);
            let (inner, _) = strip_prefix_args(args);
            if !inner.is_empty() && inner[0] != args[0] {
                out.extend(wrapper_payloads_args(&inner, depth + 1));
            }
            out
        }
        "sudo" | "doas" | "nohup" | "exec" | "command" | "builtin" | "time" | "nice" | "ionice"
        | "stdbuf" | "timeout" => {
            let (inner, _) = strip_prefix_args(args);
            if inner.len() < args.len() {
                wrapper_payloads_args(&inner, depth + 1)
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

fn is_shell_name(name: &str) -> bool {
    matches!(
        name,
        "sh" | "bash" | "dash" | "zsh" | "ksh" | "ash" | "mksh" | "posh"
    )
}

/// Extracts the `-c` payload of a shell invocation.
fn shell_payloads(args: &[String]) -> Vec<String> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            return Vec::new();
        }
        if arg == "--command" || arg == "--command=" {
            return args
                .get(index + 1)
                .cloned()
                .map(|p| vec![p])
                .unwrap_or_default();
        }
        if let Some(rest) = arg.strip_prefix("--command=") {
            return vec![rest.to_string()];
        }
        if arg.starts_with("--") {
            // Other long options take no inline short-option cluster.
            index += 1;
            continue;
        }
        let mut chars = arg.chars();
        let first = chars.next();
        if arg.len() < 2 || !matches!(first, Some('-') | Some('+')) {
            index += 1;
            continue;
        }
        let cluster: Vec<char> = arg.chars().skip(1).collect();
        let mut j = 0;
        while j < cluster.len() {
            match cluster[j] {
                'c' => {
                    let rest: String = cluster[j + 1..].iter().collect();
                    if !rest.is_empty() {
                        return vec![rest];
                    }
                    return args
                        .get(index + 1)
                        .cloned()
                        .map(|p| vec![p])
                        .unwrap_or_default();
                }
                'o' | 'O' => {
                    // -o/-O consume the next word.
                    if j + 1 == cluster.len() {
                        index += 1;
                    }
                    break;
                }
                _ => {}
            }
            j += 1;
        }
        index += 1;
    }
    Vec::new()
}

fn xargs_long_takes_arg(name: &str) -> bool {
    matches!(
        name,
        "arg-file"
            | "delimiter"
            | "max-args"
            | "max-chars"
            | "max-lines"
            | "max-procs"
            | "process-slot-var"
    )
}

fn xargs_payload(args: &[String]) -> Option<String> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            index += 1;
            break;
        }
        if arg == "-" || !arg.starts_with('-') {
            break;
        }
        if let Some(name) = arg.strip_prefix("--") {
            if name.contains('=') {
                index += 1;
                continue;
            }
            if xargs_long_takes_arg(name) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        let cluster: Vec<char> = arg.chars().skip(1).collect();
        let mut takes_next = false;
        for (j, c) in cluster.iter().enumerate() {
            if matches!(c, 'E' | 'I' | 'L' | 'n' | 'P' | 's' | 'd' | 'a') {
                if j + 1 == cluster.len() {
                    takes_next = true;
                }
                break;
            }
        }
        index += if takes_next { 2 } else { 1 };
    }
    if index >= args.len() {
        return None;
    }
    Some(args[index..].join(" "))
}

fn find_exec_payloads(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < args.len() {
        if matches!(
            args[index].as_str(),
            "-exec" | "-execdir" | "-ok" | "-okdir"
        ) {
            let mut cursor = index + 1;
            let mut parts = Vec::new();
            while cursor < args.len() && args[cursor] != ";" && args[cursor] != "+" {
                parts.push(args[cursor].clone());
                cursor += 1;
            }
            if !parts.is_empty() {
                out.push(parts.join(" "));
            }
            index = cursor;
        }
        index += 1;
    }
    out
}

fn env_split_payloads(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            return out;
        } else if arg == "-S" || arg == "--split-string" {
            if let Some(next) = args.get(index + 1) {
                out.push(next.clone());
                index += 1;
            }
        } else if let Some(rest) = arg.strip_prefix("--split-string=") {
            out.push(rest.to_string());
        } else if let Some(rest) = arg.strip_prefix("-S") {
            if !rest.is_empty() && !arg.starts_with("--") {
                out.push(rest.to_string());
            }
        } else if arg == "-u" || arg == "--unset" || arg == "-C" || arg == "--chdir" {
            index += 1;
        } else if arg.starts_with("--") {
            // Other long options do not change the command that follows.
        } else if arg.starts_with('-') {
            let cluster: Vec<char> = arg.chars().skip(1).collect();
            for (j, c) in cluster.iter().enumerate() {
                if matches!(c, 'u' | 'C' | 'S') {
                    if j + 1 == cluster.len() {
                        index += 1;
                    }
                    break;
                }
            }
        } else {
            return out;
        }
        index += 1;
    }
    out
}

/// Returns the last path component of `s`.
fn base_name(s: &str) -> &str {
    let trimmed = s.trim_end_matches('/');
    match trimmed.rfind('/') {
        Some(index) => &trimmed[index + 1..],
        None => trimmed,
    }
}

/// Removes wrappers that do not change which command actually runs, for deny
/// matching only. Wrapper options that take an argument (`sudo -u root`,
/// `env -u VAR`, `timeout 5`, ...) are understood so that an option value that
/// looks like the command cannot desynchronise the check.
pub fn strip_prefix_args(args: &[String]) -> (Vec<String>, bool) {
    let mut index = 0;
    let mut changed = false;
    while index < args.len() {
        let arg = &args[index];
        match base_name(arg) {
            "sudo" => {
                index += 1;
                changed = true;
                index = skip_sudo_options(args, index);
            }
            "doas" => {
                index += 1;
                changed = true;
                index = skip_doas_options(args, index);
            }
            "env" => {
                index += 1;
                changed = true;
                index = skip_env_options(args, index);
            }
            "nohup" | "command" | "builtin" => {
                index += 1;
                changed = true;
                index = skip_simple_options(args, index);
            }
            "exec" => {
                index += 1;
                changed = true;
                index = skip_option_args(args, index, "a", &["argv0"]);
            }
            "time" => {
                index += 1;
                changed = true;
                index = skip_option_args(args, index, "of", &["output", "format"]);
            }
            "nice" => {
                index += 1;
                changed = true;
                index = skip_option_args(args, index, "n", &["adjustment"]);
            }
            "ionice" => {
                index += 1;
                changed = true;
                index = skip_option_args(args, index, "cnp", &["class", "classdata", "pid"]);
            }
            "stdbuf" => {
                index += 1;
                changed = true;
                index = skip_option_args(args, index, "ioe", &["input", "output", "error"]);
            }
            "timeout" => {
                index += 1;
                changed = true;
                index = skip_option_args(args, index, "sk", &["signal", "kill-after"]);
                if index < args.len() && !args[index].starts_with('-') {
                    index += 1; // duration
                }
            }
            _ => {
                if is_assignment(arg) {
                    index += 1;
                    changed = true;
                    continue;
                }
                return (args[index..].to_vec(), changed);
            }
        }
    }
    (args[index.min(args.len())..].to_vec(), changed)
}

/// Removes leading wrapper prefixes from a rendered command, for deny matching.
pub fn strip_command_prefixes(norm: &str) -> String {
    let fields: Vec<String> = norm.split_whitespace().map(String::from).collect();
    let (inner, changed) = strip_prefix_args(&fields);
    if !changed {
        return norm.to_string();
    }
    inner.join(" ")
}

fn skip_sudo_options(args: &[String], mut index: usize) -> usize {
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            return index + 1;
        }
        if !arg.starts_with('-') || arg == "-" {
            return index;
        }
        if let Some(name) = arg.strip_prefix("--") {
            if name.contains('=') {
                index += 1;
            } else if matches!(
                name,
                "user"
                    | "group"
                    | "prompt"
                    | "close-from"
                    | "chdir"
                    | "role"
                    | "type"
                    | "host"
                    | "other-user"
                    | "command-timeout"
            ) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        let cluster: Vec<char> = arg.chars().skip(1).collect();
        let mut takes_next = false;
        for (j, c) in cluster.iter().enumerate() {
            if matches!(
                c,
                'u' | 'g' | 'p' | 'C' | 'D' | 'R' | 'T' | 'h' | 'r' | 't' | 'U'
            ) {
                if j + 1 == cluster.len() {
                    takes_next = true;
                }
                break;
            }
        }
        index += if takes_next { 2 } else { 1 };
    }
    index
}

fn skip_doas_options(args: &[String], mut index: usize) -> usize {
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            return index + 1;
        }
        if !arg.starts_with('-') || arg == "-" {
            return index;
        }
        if arg.starts_with("--") {
            if arg.starts_with("--user=") {
                index += 1;
            } else if arg == "--user" {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if let Some(rest) = arg.strip_prefix("-u") {
            if rest.is_empty() {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        index += 1;
    }
    index
}

fn skip_env_options(args: &[String], mut index: usize) -> usize {
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            return index + 1;
        }
        if !arg.starts_with('-') || arg == "-" {
            return index;
        }
        if arg.starts_with("--") {
            if arg.starts_with("--unset=")
                || arg.starts_with("--chdir=")
                || arg.starts_with("--split-string=")
            {
                index += 1;
                continue;
            }
            if arg == "--unset" || arg == "--chdir" || arg == "--split-string" {
                index += 2;
                continue;
            }
            index += 1;
            continue;
        }
        let cluster: Vec<char> = arg.chars().skip(1).collect();
        let mut takes_next = false;
        for (j, c) in cluster.iter().enumerate() {
            if matches!(c, 'u' | 'C' | 'S') {
                if j + 1 == cluster.len() {
                    takes_next = true;
                }
                break;
            }
        }
        index += if takes_next { 2 } else { 1 };
    }
    index
}

fn skip_simple_options(args: &[String], mut index: usize) -> usize {
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            return index + 1;
        }
        if !arg.starts_with('-') || arg == "-" {
            return index;
        }
        index += 1;
    }
    index
}

fn skip_option_args(
    args: &[String],
    mut index: usize,
    short_takes_arg: &str,
    long_takes_arg: &[&str],
) -> usize {
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            return index + 1;
        }
        if !arg.starts_with('-') || arg == "-" {
            return index;
        }
        if let Some(name) = arg.strip_prefix("--") {
            if name.contains('=') {
                index += 1;
            } else if long_takes_arg.contains(&name) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        let cluster: Vec<char> = arg.chars().skip(1).collect();
        let mut takes_next = false;
        for (j, c) in cluster.iter().enumerate() {
            if short_takes_arg.contains(*c) {
                if j + 1 == cluster.len() {
                    takes_next = true;
                }
                break;
            }
        }
        index += if takes_next { 2 } else { 1 };
    }
    index
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(command: &str) -> Vec<String> {
        analyze_shell(command)
            .unwrap()
            .commands
            .iter()
            .map(SimpleCommand::text)
            .collect()
    }

    #[test]
    fn parses_simple_commands() {
        assert_eq!(texts("git status"), vec!["git status"]);
        assert_eq!(texts("ls *.go"), vec!["ls *.go"]);
        assert_eq!(
            texts("cat 'file with spaces.txt'"),
            vec!["cat file with spaces.txt"]
        );
        assert_eq!(texts("\"git\" \"status\""), vec!["git status"]);
        assert_eq!(texts("find . -name '*.go'"), vec!["find . -name *.go"]);
    }

    #[test]
    fn records_assignments_separately() {
        let analysis = analyze_shell("FOO=bar ls").unwrap();
        assert_eq!(analysis.commands[0].assigns, vec!["FOO=bar"]);
        assert_eq!(analysis.commands[0].arg_texts(), vec!["ls"]);
        assert!(!analysis.commands[0].all_literal());
    }

    #[test]
    fn splits_lists_and_pipelines() {
        assert_eq!(texts("git status && id"), vec!["git status", "id"]);
        assert_eq!(texts("git status; id"), vec!["git status", "id"]);
        assert_eq!(texts("git status | id"), vec!["git status", "id"]);
        assert_eq!(texts("git status || id"), vec!["git status", "id"]);
        assert!(analyze_shell("git status &").unwrap().has_background);
        assert!(!analyze_shell("git status").unwrap().has_background);
    }

    #[test]
    fn records_redirections() {
        let analysis = analyze_shell("cat a > b").unwrap();
        assert!(analysis.has_redir);
        assert!(analysis.redirects.contains(&"> b".to_string()));
        assert!(!analysis.single_simple);

        let analysis = analyze_shell("echo x &> /dev/sda").unwrap();
        assert!(analysis.redirects.contains(&"&> /dev/sda".to_string()));
        assert!(analysis.redirects.contains(&"> /dev/sda".to_string()));

        let analysis = analyze_shell("cat a < b").unwrap();
        assert!(analysis.redirects.contains(&"< b".to_string()));
    }

    #[test]
    fn inspects_substitutions() {
        let analysis = analyze_shell("echo $(id)").unwrap();
        assert_eq!(analysis.commands[0].text(), "echo $(...)");
        assert!(analysis.commands.iter().any(|c| c.text() == "id"));

        let analysis = analyze_shell("echo `id`").unwrap();
        assert_eq!(analysis.commands[0].text(), "echo `...`");
        assert!(analysis.commands.iter().any(|c| c.text() == "id"));

        let analysis = analyze_shell("cat <(id)").unwrap();
        assert_eq!(analysis.commands[0].text(), "cat <(...)");
        assert!(analysis.commands.iter().any(|c| c.text() == "id"));

        let analysis = analyze_shell("cat >(id)").unwrap();
        assert_eq!(analysis.commands[0].text(), "cat >(...)");
    }

    #[test]
    fn parametrisation_is_not_literal() {
        let analysis = analyze_shell("git $FLAG status").unwrap();
        assert_eq!(analysis.commands[0].text(), "git $FLAG status");
        assert!(!analysis.commands[0].all_literal());

        let analysis = analyze_shell("echo ${HOME}").unwrap();
        assert_eq!(analysis.commands[0].text(), "echo ${HOME}");

        let analysis = analyze_shell("echo $((1 + 2))").unwrap();
        assert_eq!(analysis.commands[0].text(), "echo $((...))");
    }

    #[test]
    fn braces_are_words_unless_expanded() {
        assert_eq!(
            texts("find . -exec curl x {} \\;"),
            vec!["find . -exec curl x {} ;"]
        );
        let analysis = analyze_shell("echo {a,b}").unwrap();
        assert_eq!(analysis.commands[0].text(), "echo a,b");
        assert!(!analysis.commands[0].all_literal());
    }

    #[test]
    fn function_definitions_set_the_flag() {
        let analysis = analyze_shell("bomb(){ bomb|bomb& }; bomb").unwrap();
        assert!(analysis.has_func);
        assert!(analysis.has_background);
    }

    #[test]
    fn fd_prefixes_are_not_arguments() {
        let analysis = analyze_shell("cat a 2> err").unwrap();
        assert_eq!(analysis.commands[0].arg_texts(), vec!["cat", "a"]);
    }

    #[test]
    fn unterminated_input_is_an_error() {
        assert!(matches!(
            analyze_shell("echo 'unterminated"),
            Err(ShellError::Unterminated { .. })
        ));
        assert!(matches!(
            analyze_shell("echo \"unterminated"),
            Err(ShellError::Unterminated { .. })
        ));
    }

    #[test]
    fn shell_segments_handles_operators() {
        assert_eq!(
            shell_segments("a && b || c; d | e\nf"),
            vec!["a", "b", "c", "d", "e", "f"]
        );
        assert_eq!(shell_segments("(a)"), vec!["a"]);
    }

    #[test]
    fn nested_substitutions_in_parameter_expansions_are_analysed() {
        let cases = [
            "echo ${x:-$(rm -rf /etc)}",
            "echo ${x:-`rm -rf /etc`}",
            "echo $(( $(rm -rf /etc) ))",
        ];
        for command in cases {
            let texts = command_texts_for_deny(command);
            assert!(
                texts.iter().any(|text| text == "rm -rf /etc"),
                "nested command not extracted from {command:?}: {texts:?}"
            );
            assert!(
                crate::rules::default_bash_deny_reason(command).is_some(),
                "destructive deny engine missed {command:?}"
            );
        }
    }

    #[test]
    fn command_texts_include_wrappers() {
        let texts = command_texts_for_deny("sh -c 'curl x'");
        assert!(texts.iter().any(|t| t == "curl x"));
        assert!(texts.iter().any(|t| t == "sh -c curl x"));
    }

    #[test]
    fn allow_texts_fail_closed() {
        assert!(allow_command_texts("git status").is_some());
        assert!(allow_command_texts("git status && id").is_some());
        assert!(allow_command_texts("git status > out").is_none());
        assert!(allow_command_texts("git status &").is_none());
        assert!(allow_command_texts("git status $(id)").is_none());
        assert!(allow_command_texts("FOO=bar git status").is_none());
        assert!(allow_command_texts("").is_none());
    }

    #[test]
    fn keywords_do_not_hide_commands() {
        assert_eq!(
            texts("if true; then rm -rf /; fi"),
            vec!["true", "rm -rf /"]
        );
        assert_eq!(texts("for x in a b; do rm x; done"), vec!["rm x"]);
        assert_eq!(texts("while true; do rm x; done"), vec!["true", "rm x"]);
    }

    #[test]
    fn strip_prefixes_understands_option_values() {
        assert_eq!(strip_command_prefixes("sudo -u root rm -rf /"), "rm -rf /");
        assert_eq!(strip_command_prefixes("env -u VAR rm -rf /"), "rm -rf /");
        assert_eq!(strip_command_prefixes("timeout 5 rm -rf /"), "rm -rf /");
        assert_eq!(strip_command_prefixes("rm -rf /"), "rm -rf /");
    }

    #[test]
    fn collapse_spaces_trims_and_squeezes() {
        assert_eq!(collapse_spaces("  a   b \n c "), "a b c");
        assert_eq!(collapse_spaces(""), "");
    }

    #[test]
    fn assignment_detection() {
        assert!(is_assignment("FOO=bar"));
        assert!(is_assignment("_x1="));
        assert!(!is_assignment("=bar"));
        assert!(!is_assignment("1FOO=bar"));
        assert!(!is_assignment("./FOO=bar"));
        assert!(!is_assignment("foo"));
    }
}
