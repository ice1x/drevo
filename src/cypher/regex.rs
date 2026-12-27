//! A small, dependency-free regular-expression engine for the Cypher
//! `=~` operator.
//!
//! # Why hand-rolled?
//!
//! drevo deliberately keeps its production dependency tree minimal - every
//! algorithmic building block so far (the FTS trigram tokenizer, the Porter
//! stemmer, BM25 ranking, the HNSW vector index, the cost-based planner) is
//! written from scratch rather than pulled from crates.io. The `Cargo.toml`
//! even notes that the `regex` crate is intentionally kept *out* of the
//! production tree. Supporting `=~` by adding a third-party regex engine
//! would cut against that grain, so this module provides the small subset of
//! Java/Neo4j regular-expression syntax that real Cypher queries use.
//!
//! # Semantics
//!
//! Neo4j's `=~` matches the **entire** string (it behaves like
//! `java.util.regex.Matcher::matches`, not `find`), so
//! [`Regex::is_match`](crate::cypher::regex::Regex::is_match) is anchored at
//! both ends regardless of explicit `^` / `$`.
//!
//! # Supported syntax
//!
//! * Literal characters (Unicode).
//! * `.` - any character except a newline.
//! * Quantifiers `*`, `+`, `?`, `{n}`, `{n,}`, `{n,m}`, greedy by default,
//!   lazy when suffixed with `?` (e.g. `a+?`). A possessive `+` suffix is
//!   accepted but treated as greedy.
//! * Character classes `[...]`, including ranges (`a-z`), negation (`[^...]`),
//!   and the predefined shortcuts below.
//! * Predefined classes `\d \D \w \W \s \S` (ASCII semantics).
//! * Escapes: `\n \t \r \f \0` and `\<metachar>` for a literal metacharacter.
//! * Anchors `^` and `$` (zero-width; redundant under full-match anchoring).
//! * Alternation `a|b`.
//! * Grouping `(...)` and non-capturing `(?:...)` - capture groups are parsed
//!   but not captured, which is all `=~` (a boolean predicate) needs.
//! * The inline case-insensitive flag `(?i)`. Because scoped flag groups add
//!   significant complexity for little Cypher value, a `(?i)` anywhere in the
//!   pattern turns case-insensitivity on for the **whole** expression.
//!
//! # Robustness
//!
//! `=~` only asks whether the whole string matches, so the pattern is
//! compiled to a small program and run as a set of threads over the input
//! (a Pike VM): one pass, no backtracking, no recursion per input character.
//! Time is bounded by input length times program size, and the stack does not
//! grow with the input, so a long string cannot overflow it. A step budget
//! still caps the work; exhausting it, or a pattern whose program would be too
//! large, yields
//! [`RegexError::Complexity`](crate::cypher::regex::RegexError::Complexity).
//! Groups may nest [`MAX_GROUP_DEPTH`] deep.

/// Maximum number of thread steps (input characters times live program
/// positions) before [`RegexError::Complexity`] is returned: a megabyte of
/// text against a pattern of a few dozen positions, in well under a second.
const MATCH_BUDGET: u64 = 100_000_000;

/// Maximum number of instructions a compiled pattern may have. Counted
/// repetition copies its group (`(...){1000}`), so nested counts multiply.
const MAX_PROGRAM: usize = 100_000;

/// How deeply groups may nest. Parsing and compiling recurse once per level.
pub const MAX_GROUP_DEPTH: usize = 200;

/// Errors produced while compiling or evaluating a [`Regex`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RegexError {
    /// The pattern is not valid regular-expression syntax.
    #[error("invalid regular expression: {0}")]
    Syntax(String),
    /// Matching exceeded the backtracking budget - the pattern is too complex
    /// to evaluate against this input.
    #[error("regular expression too complex to evaluate")]
    Complexity,
}

/// A single item inside a character class (or a standalone predefined class).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClassItem {
    Char(char),
    Range(char, char),
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
}

impl ClassItem {
    fn matches(&self, c: char, ci: bool) -> bool {
        match self {
            ClassItem::Char(x) => char_eq(*x, c, ci),
            ClassItem::Range(a, b) => {
                let inr = |x: char| x >= *a && x <= *b;
                inr(c) || (ci && (inr(c.to_ascii_lowercase()) || inr(c.to_ascii_uppercase())))
            }
            ClassItem::Digit => c.is_ascii_digit(),
            ClassItem::NotDigit => !c.is_ascii_digit(),
            ClassItem::Word => c.is_ascii_alphanumeric() || c == '_',
            ClassItem::NotWord => !(c.is_ascii_alphanumeric() || c == '_'),
            ClassItem::Space => c.is_ascii_whitespace(),
            ClassItem::NotSpace => !c.is_ascii_whitespace(),
        }
    }
}

/// The parsed regular-expression tree.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Node {
    /// The empty pattern - matches zero-width.
    Empty,
    /// A single literal character.
    Literal(char),
    /// `.` - any character except `\n`.
    AnyChar,
    /// `^` - start-of-input assertion.
    Start,
    /// `$` - end-of-input assertion.
    End,
    /// A `[...]` character class (or a standalone `\d` style shortcut).
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
    /// A sequence of sub-patterns matched in order.
    Concat(Vec<Node>),
    /// Alternation - the first branch that matches wins.
    Alternate(Vec<Node>),
    /// A quantified sub-pattern: `node` repeated between `min` and `max`
    /// times (`max == None` means unbounded), greedy or lazy.
    Repeat {
        node: Box<Node>,
        min: usize,
        max: Option<usize>,
        greedy: bool,
    },
}

fn char_eq(pat: char, c: char, ci: bool) -> bool {
    if ci {
        pat.eq_ignore_ascii_case(&c)
    } else {
        pat == c
    }
}

/// A compiled regular expression, ready to match against any number of
/// inputs.
#[derive(Debug, Clone)]
pub struct Regex {
    program: Vec<Inst>,
    case_insensitive: bool,
}

/// One instruction of a compiled pattern.
#[derive(Debug, Clone)]
enum Inst {
    /// Consume one character equal to this one.
    Char(char),
    /// Consume one character other than `\n`.
    Any,
    /// Consume one character in (or, `negated`, not in) the class.
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
    /// Continue at both targets.
    Split(usize, usize),
    /// Continue at the target.
    Jmp(usize),
    /// Continue only at the start of the input.
    Start,
    /// Continue only at the end of the input.
    End,
    /// The pattern matched.
    Match,
}

impl Regex {
    /// Compile `pattern` into a [`Regex`].
    ///
    /// # Errors
    ///
    /// Returns [`RegexError::Syntax`] if the pattern is malformed.
    pub fn compile(pattern: &str) -> Result<Self, RegexError> {
        let mut parser = Parser {
            chars: pattern.chars().collect(),
            pos: 0,
            ci: false,
            depth: 0,
        };
        let root = parser.parse_alternation()?;
        if parser.pos != parser.chars.len() {
            return Err(RegexError::Syntax(format!(
                "unexpected `{}` at position {}",
                parser.chars[parser.pos], parser.pos
            )));
        }
        let mut program = Vec::new();
        emit(&root, &mut program)?;
        program.push(Inst::Match);
        Ok(Regex {
            program,
            case_insensitive: parser.ci,
        })
    }

    /// Return `true` if the **entire** `input` is matched by this expression,
    /// mirroring Neo4j `=~` (Java `Matcher::matches`) semantics.
    ///
    /// # Errors
    ///
    /// Returns [`RegexError::Complexity`] if matching exhausts the
    /// backtracking budget.
    pub fn is_match(&self, input: &str) -> Result<bool, RegexError> {
        let chars: Vec<char> = input.chars().collect();
        let len = chars.len();
        let prog = &self.program;
        // `seen[pc] == pos + 1`: instruction `pc` is already a thread at `pos`.
        let mut seen = vec![0usize; prog.len()];
        let mut stack = Vec::new();
        let mut now = Vec::new();
        let mut next = Vec::new();
        let mut budget = MATCH_BUDGET;
        add_thread(prog, &mut now, &mut seen, &mut stack, 0, 0, len);
        for pos in 0..=len {
            budget = budget
                .checked_sub(now.len() as u64)
                .ok_or(RegexError::Complexity)?;
            next.clear();
            // `None` past the last character.
            let current = chars.get(pos).copied();
            for &pc in &now {
                let step = match (&prog[pc], current) {
                    (Inst::Match, None) => return Ok(true),
                    (Inst::Match, Some(_)) | (_, None) => false,
                    (Inst::Char(c), Some(x)) => char_eq(*c, x, self.case_insensitive),
                    (Inst::Any, Some(x)) => x != '\n',
                    (Inst::Class { negated, items }, Some(x)) => {
                        items.iter().any(|it| it.matches(x, self.case_insensitive)) != *negated
                    }
                    (Inst::Split(..) | Inst::Jmp(_) | Inst::Start | Inst::End, Some(_)) => false,
                };
                if step {
                    add_thread(prog, &mut next, &mut seen, &mut stack, pc + 1, pos + 1, len);
                }
            }
            if next.is_empty() && pos < len {
                return Ok(false);
            }
            std::mem::swap(&mut now, &mut next);
        }
        Ok(false)
    }
}

/// Convenience: compile `pattern` and test `input` against it in one call.
///
/// # Errors
///
/// Propagates [`RegexError::Syntax`] from compilation and
/// [`RegexError::Complexity`] from matching.
pub fn full_match(pattern: &str, input: &str) -> Result<bool, RegexError> {
    Regex::compile(pattern)?.is_match(input)
}

// ===== Compiling and matching ==============================================

/// Append the instructions for `node` to `prog`.
fn emit(node: &Node, prog: &mut Vec<Inst>) -> Result<(), RegexError> {
    if prog.len() > MAX_PROGRAM {
        return Err(RegexError::Complexity);
    }
    match node {
        Node::Empty => {}
        Node::Literal(c) => prog.push(Inst::Char(*c)),
        Node::AnyChar => prog.push(Inst::Any),
        Node::Start => prog.push(Inst::Start),
        Node::End => prog.push(Inst::End),
        Node::Class { negated, items } => prog.push(Inst::Class {
            negated: *negated,
            items: items.clone(),
        }),
        Node::Concat(nodes) => {
            for n in nodes {
                emit(n, prog)?;
            }
        }
        Node::Alternate(alts) => {
            // split L1, next; L1: a; jmp end; next: split L2, ...; last
            let mut jumps = Vec::new();
            for (i, alt) in alts.iter().enumerate() {
                if i + 1 < alts.len() {
                    let split = prog.len();
                    prog.push(Inst::Split(split + 1, 0));
                    emit(alt, prog)?;
                    jumps.push(prog.len());
                    prog.push(Inst::Jmp(0));
                    let after = prog.len();
                    prog[split] = Inst::Split(split + 1, after);
                } else {
                    emit(alt, prog)?;
                }
            }
            let end = prog.len();
            for j in jumps {
                prog[j] = Inst::Jmp(end);
            }
        }
        // Greedy and lazy match the same strings; `=~` only asks whether the
        // whole input matches, so the preference does not matter.
        Node::Repeat { node, min, max, .. } => {
            for _ in 0..*min {
                emit(node, prog)?;
            }
            match max {
                None => {
                    // loop: split body, out; body; jmp loop
                    let split = prog.len();
                    prog.push(Inst::Split(split + 1, 0));
                    emit(node, prog)?;
                    prog.push(Inst::Jmp(split));
                    let out = prog.len();
                    prog[split] = Inst::Split(split + 1, out);
                }
                Some(max) => {
                    // Each optional copy may be skipped to the end.
                    let mut splits = Vec::new();
                    for _ in *min..*max {
                        splits.push(prog.len());
                        prog.push(Inst::Split(0, 0));
                        emit(node, prog)?;
                    }
                    let out = prog.len();
                    for sp in splits {
                        prog[sp] = Inst::Split(sp + 1, out);
                    }
                }
            }
        }
    }
    if prog.len() > MAX_PROGRAM {
        return Err(RegexError::Complexity);
    }
    Ok(())
}

/// Add a thread at instruction `pc` for input position `pos` to `list`,
/// following jumps, splits and assertions (which consume nothing) with an
/// explicit stack, so a long chain of them cannot overflow the call stack.
fn add_thread(
    prog: &[Inst],
    list: &mut Vec<usize>,
    seen: &mut [usize],
    stack: &mut Vec<usize>,
    pc: usize,
    pos: usize,
    len: usize,
) {
    stack.push(pc);
    while let Some(pc) = stack.pop() {
        if seen[pc] == pos + 1 {
            continue;
        }
        seen[pc] = pos + 1;
        match prog[pc] {
            Inst::Jmp(to) => stack.push(to),
            Inst::Split(a, b) => {
                stack.push(b);
                stack.push(a);
            }
            Inst::Start => {
                if pos == 0 {
                    stack.push(pc + 1);
                }
            }
            Inst::End => {
                if pos == len {
                    stack.push(pc + 1);
                }
            }
            _ => list.push(pc),
        }
    }
}

// ===== Parsing ==============================================================

struct Parser {
    chars: Vec<char>,
    pos: usize,
    ci: bool,
    /// Groups open around the current position.
    depth: usize,
}

/// One element of a character class as read from the source - either a
/// predefined shortcut or a plain character (which may begin a range).
enum ClassAtom {
    Shortcut(ClassItem),
    Ch(char),
}

impl Parser {
    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.chars.get(self.pos + n).copied()
    }

    fn parse_alternation(&mut self) -> Result<Node, RegexError> {
        let mut branches = vec![self.parse_concat()?];
        while self.peek() == Some('|') {
            self.pos += 1;
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            match branches.pop() {
                Some(node) => Ok(node),
                None => Ok(Node::Empty),
            }
        } else {
            Ok(Node::Alternate(branches))
        }
    }

    fn parse_concat(&mut self) -> Result<Node, RegexError> {
        let mut items = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            items.push(self.parse_repeat()?);
        }
        match items.pop() {
            None => Ok(Node::Empty),
            Some(only) if items.is_empty() => Ok(only),
            Some(last) => {
                items.push(last);
                Ok(Node::Concat(items))
            }
        }
    }

    fn parse_repeat(&mut self) -> Result<Node, RegexError> {
        let atom = self.parse_atom()?;
        match self.peek() {
            Some('*') => {
                self.pos += 1;
                Ok(self.finish_quant(atom, 0, None))
            }
            Some('+') => {
                self.pos += 1;
                Ok(self.finish_quant(atom, 1, None))
            }
            Some('?') => {
                self.pos += 1;
                Ok(self.finish_quant(atom, 0, Some(1)))
            }
            Some('{') => {
                if let Some((min, max)) = self.try_parse_brace() {
                    Ok(self.finish_quant(atom, min, max))
                } else {
                    // Not a well-formed quantifier - leave `{` for the next
                    // iteration to consume as a literal atom.
                    Ok(atom)
                }
            }
            _ => Ok(atom),
        }
    }

    /// Consume an optional laziness/possessive suffix and build a `Repeat`.
    fn finish_quant(&mut self, atom: Node, min: usize, max: Option<usize>) -> Node {
        let greedy = match self.peek() {
            // lazy
            Some('?') => {
                self.pos += 1;
                false
            }
            // possessive - accepted, evaluated as greedy
            Some('+') => {
                self.pos += 1;
                true
            }
            _ => true,
        };
        Node::Repeat {
            node: Box::new(atom),
            min,
            max,
            greedy,
        }
    }

    /// Attempt to parse a `{n}` / `{n,}` / `{n,m}` brace quantifier. Returns
    /// `None` (without advancing) if the text after `{` is not a well-formed
    /// quantifier, so the caller can treat `{` as a literal.
    fn try_parse_brace(&mut self) -> Option<(usize, Option<usize>)> {
        let start = self.pos;
        debug_assert_eq!(self.peek(), Some('{'));
        self.pos += 1;
        let min = self.read_number();
        let result = match self.peek() {
            Some('}') => match min {
                Some(n) => {
                    self.pos += 1;
                    Some((n, Some(n)))
                }
                None => None,
            },
            Some(',') => {
                self.pos += 1;
                let max = self.read_number();
                match (min, self.peek()) {
                    (Some(n), Some('}')) => {
                        self.pos += 1;
                        Some((n, max))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        if result.is_none() {
            self.pos = start;
        }
        result
    }

    fn read_number(&mut self) -> Option<usize> {
        let start = self.pos;
        let mut val: usize = 0;
        while let Some(c) = self.peek() {
            if let Some(d) = c.to_digit(10) {
                val = val.saturating_mul(10).saturating_add(d as usize);
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            None
        } else {
            Some(val)
        }
    }

    fn parse_atom(&mut self) -> Result<Node, RegexError> {
        let c = self
            .peek()
            .ok_or_else(|| RegexError::Syntax("unexpected end of pattern".into()))?;
        match c {
            '(' => self.parse_group(),
            '[' => self.parse_class(),
            '.' => {
                self.pos += 1;
                Ok(Node::AnyChar)
            }
            '^' => {
                self.pos += 1;
                Ok(Node::Start)
            }
            '$' => {
                self.pos += 1;
                Ok(Node::End)
            }
            '\\' => self.parse_escape(),
            '*' | '+' | '?' => Err(RegexError::Syntax(format!(
                "dangling quantifier `{c}` with nothing to repeat"
            ))),
            _ => {
                self.pos += 1;
                Ok(Node::Literal(c))
            }
        }
    }

    fn parse_group(&mut self) -> Result<Node, RegexError> {
        self.pos += 1; // consume '('
        if self.peek() == Some('?') {
            self.pos += 1;
            match self.peek() {
                Some(':') => {
                    self.pos += 1; // non-capturing group
                }
                Some('i') => {
                    self.pos += 1;
                    self.ci = true;
                    match self.peek() {
                        // `(?i)` - a flag toggle; matches zero-width.
                        Some(')') => {
                            self.pos += 1;
                            return Ok(Node::Empty);
                        }
                        // `(?i:...)` - scoped form; the flag is applied
                        // globally (documented simplification), the group is
                        // otherwise non-capturing.
                        Some(':') => {
                            self.pos += 1;
                        }
                        _ => {
                            return Err(RegexError::Syntax("unsupported inline flag group".into()));
                        }
                    }
                }
                _ => {
                    return Err(RegexError::Syntax(
                        "unsupported `(?...)` group construct".into(),
                    ));
                }
            }
        }
        if self.depth >= MAX_GROUP_DEPTH {
            return Err(RegexError::Syntax(format!(
                "groups nest deeper than {MAX_GROUP_DEPTH} levels"
            )));
        }
        self.depth += 1;
        let inner = self.parse_alternation();
        self.depth -= 1;
        let inner = inner?;
        if self.peek() != Some(')') {
            return Err(RegexError::Syntax("unclosed group `(`".into()));
        }
        self.pos += 1; // consume ')'
        Ok(inner)
    }

    fn parse_escape(&mut self) -> Result<Node, RegexError> {
        self.pos += 1; // consume '\'
        let c = self
            .peek()
            .ok_or_else(|| RegexError::Syntax("dangling escape `\\` at end of pattern".into()))?;
        self.pos += 1;
        let node = match c {
            'd' => Node::Class {
                negated: false,
                items: vec![ClassItem::Digit],
            },
            'D' => Node::Class {
                negated: false,
                items: vec![ClassItem::NotDigit],
            },
            'w' => Node::Class {
                negated: false,
                items: vec![ClassItem::Word],
            },
            'W' => Node::Class {
                negated: false,
                items: vec![ClassItem::NotWord],
            },
            's' => Node::Class {
                negated: false,
                items: vec![ClassItem::Space],
            },
            'S' => Node::Class {
                negated: false,
                items: vec![ClassItem::NotSpace],
            },
            other => Node::Literal(escape_char(other)),
        };
        Ok(node)
    }

    fn parse_class(&mut self) -> Result<Node, RegexError> {
        self.pos += 1; // consume '['
        let negated = if self.peek() == Some('^') {
            self.pos += 1;
            true
        } else {
            false
        };
        let mut items = Vec::new();
        let mut first = true;
        loop {
            match self.peek() {
                None => return Err(RegexError::Syntax("unclosed character class `[`".into())),
                // A `]` immediately after `[` or `[^` is a literal `]`.
                Some(']') if !first => {
                    self.pos += 1;
                    break;
                }
                _ => {}
            }
            first = false;
            let atom = self.read_class_atom()?;
            match atom {
                ClassAtom::Shortcut(s) => items.push(s),
                ClassAtom::Ch(lo) => {
                    // A `-` that is followed by another class atom (and not the
                    // closing `]`) forms a range.
                    if self.peek() == Some('-')
                        && self.peek_at(1).is_some()
                        && self.peek_at(1) != Some(']')
                    {
                        self.pos += 1; // consume '-'
                        match self.read_class_atom()? {
                            ClassAtom::Ch(hi) => {
                                if lo > hi {
                                    return Err(RegexError::Syntax(format!(
                                        "character class range out of order: {lo}-{hi}"
                                    )));
                                }
                                items.push(ClassItem::Range(lo, hi));
                            }
                            // `[a-\d]` and similar: treat `-` literally.
                            ClassAtom::Shortcut(s) => {
                                items.push(ClassItem::Char(lo));
                                items.push(ClassItem::Char('-'));
                                items.push(s);
                            }
                        }
                    } else {
                        items.push(ClassItem::Char(lo));
                    }
                }
            }
        }
        Ok(Node::Class { negated, items })
    }

    fn read_class_atom(&mut self) -> Result<ClassAtom, RegexError> {
        let c = self
            .peek()
            .ok_or_else(|| RegexError::Syntax("unclosed character class `[`".into()))?;
        if c == '\\' {
            self.pos += 1;
            let e = self
                .peek()
                .ok_or_else(|| RegexError::Syntax("dangling escape in character class".into()))?;
            self.pos += 1;
            Ok(match e {
                'd' => ClassAtom::Shortcut(ClassItem::Digit),
                'D' => ClassAtom::Shortcut(ClassItem::NotDigit),
                'w' => ClassAtom::Shortcut(ClassItem::Word),
                'W' => ClassAtom::Shortcut(ClassItem::NotWord),
                's' => ClassAtom::Shortcut(ClassItem::Space),
                'S' => ClassAtom::Shortcut(ClassItem::NotSpace),
                other => ClassAtom::Ch(escape_char(other)),
            })
        } else {
            self.pos += 1;
            Ok(ClassAtom::Ch(c))
        }
    }
}

/// Map a backslash-escaped character to the character it denotes. Recognised
/// control escapes expand; everything else (including metacharacters) is the
/// literal character itself.
fn escape_char(c: char) -> char {
    match c {
        'n' => '\n',
        't' => '\t',
        'r' => '\r',
        'f' => '\u{0C}',
        '0' => '\0',
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pat: &str, input: &str) -> bool {
        full_match(pat, input).unwrap_or_else(|e| panic!("pattern `{pat}` failed: {e}"))
    }

    // ----- literals & full-match anchoring ---------------------------------

    #[test]
    fn literal_requires_full_match() {
        assert!(m("abc", "abc"));
        assert!(!m("abc", "abcd"));
        assert!(!m("abc", "xabc"));
        assert!(!m("abc", "ab"));
    }

    #[test]
    fn empty_pattern_matches_only_empty_string() {
        assert!(m("", ""));
        assert!(!m("", "a"));
    }

    #[test]
    fn unicode_literals_match() {
        assert!(m("café", "café"));
        assert!(m("日本語", "日本語"));
        assert!(m("🎉", "🎉"));
        assert!(!m("café", "cafe"));
    }

    // ----- dot -------------------------------------------------------------

    #[test]
    fn dot_matches_any_char_except_newline() {
        assert!(m("a.c", "abc"));
        assert!(m("a.c", "a c"));
        assert!(m("...", "xyz"));
        assert!(!m("a.c", "a\nc"));
        assert!(!m(".", ""));
    }

    // ----- quantifiers -----------------------------------------------------

    #[test]
    fn star_matches_zero_or_more() {
        assert!(m("ab*", "a"));
        assert!(m("ab*", "ab"));
        assert!(m("ab*", "abbbb"));
        assert!(!m("ab*", "abx"));
    }

    #[test]
    fn plus_matches_one_or_more() {
        assert!(!m("ab+", "a"));
        assert!(m("ab+", "ab"));
        assert!(m("ab+", "abbb"));
    }

    #[test]
    fn question_matches_zero_or_one() {
        assert!(m("ab?c", "ac"));
        assert!(m("ab?c", "abc"));
        assert!(!m("ab?c", "abbc"));
    }

    #[test]
    fn brace_quantifiers() {
        assert!(m("a{3}", "aaa"));
        assert!(!m("a{3}", "aa"));
        assert!(!m("a{3}", "aaaa"));
        assert!(m("a{2,4}", "aa"));
        assert!(m("a{2,4}", "aaaa"));
        assert!(!m("a{2,4}", "a"));
        assert!(!m("a{2,4}", "aaaaa"));
        assert!(m("a{2,}", "aaaaa"));
        assert!(!m("a{2,}", "a"));
    }

    #[test]
    fn malformed_brace_is_literal() {
        assert!(m("a{b", "a{b"));
        assert!(m("a{,3}x", "a{,3}x"));
    }

    #[test]
    fn lazy_quantifier_still_full_matches() {
        // Laziness changes which split wins, but full-match makes both ends
        // anchored so the whole string must still be consumed.
        assert!(m("a+?", "aaa"));
        assert!(m("a.*?b", "axxxb"));
        assert!(!m("a.*?b", "axxx"));
    }

    // ----- character classes ----------------------------------------------

    #[test]
    fn class_membership_and_ranges() {
        assert!(m("[abc]", "b"));
        assert!(!m("[abc]", "d"));
        assert!(m("[a-z]+", "hello"));
        assert!(!m("[a-z]+", "Hello"));
        assert!(m("[0-9a-fA-F]+", "DeadBeef00"));
    }

    #[test]
    fn negated_class() {
        assert!(m("[^0-9]+", "abc"));
        assert!(!m("[^0-9]+", "ab9"));
        assert!(m("a[^b]c", "axc"));
        assert!(!m("a[^b]c", "abc"));
    }

    #[test]
    fn class_special_chars() {
        // A leading `]` is a literal; `-` at the end is literal too.
        assert!(m("[]a]+", "]a]a"));
        assert!(m("[a-]+", "a-a-"));
    }

    #[test]
    fn class_with_shortcuts() {
        assert!(m("[\\d.]+", "3.14"));
        assert!(!m("[\\d.]+", "3,14"));
    }

    // ----- predefined classes ---------------------------------------------

    #[test]
    fn digit_word_space_shortcuts() {
        assert!(m("\\d{4}", "2026"));
        assert!(!m("\\d{4}", "20x6"));
        assert!(m("\\w+", "hello_World99"));
        assert!(!m("\\w+", "no spaces"));
        assert!(m("a\\sb", "a b"));
        assert!(m("a\\sb", "a\tb"));
        assert!(m("\\S+", "nogaps"));
        assert!(m("\\D+", "letters"));
        assert!(m("\\W+", "!@#"));
    }

    // ----- anchors ---------------------------------------------------------

    #[test]
    fn explicit_anchors_are_consistent_with_full_match() {
        assert!(m("^abc$", "abc"));
        assert!(!m("^abc$", "xabc"));
        assert!(m("^$", ""));
    }

    // ----- alternation & groups --------------------------------------------

    #[test]
    fn alternation() {
        assert!(m("cat|dog", "cat"));
        assert!(m("cat|dog", "dog"));
        assert!(!m("cat|dog", "cow"));
    }

    #[test]
    fn groups_and_repetition() {
        assert!(m("(ab)+", "ababab"));
        assert!(!m("(ab)+", "aba"));
        assert!(m("(cat|dog)s?", "cats"));
        assert!(m("(cat|dog)s?", "dog"));
        assert!(m("(?:foo)+bar", "foofoobar"));
    }

    #[test]
    fn nested_groups() {
        assert!(m("((a|b)c)+", "acbcac"));
        assert!(!m("((a|b)c)+", "acb"));
    }

    // ----- escapes ---------------------------------------------------------

    #[test]
    fn escaped_metacharacters_are_literal() {
        assert!(m("a\\.b", "a.b"));
        assert!(!m("a\\.b", "axb"));
        assert!(m("\\(\\)", "()"));
        assert!(m("a\\+", "a+"));
        assert!(m("c:\\\\tmp", "c:\\tmp"));
    }

    #[test]
    fn control_escapes() {
        assert!(m("a\\tb", "a\tb"));
        assert!(m("a\\nb", "a\nb"));
    }

    // ----- case-insensitive flag -------------------------------------------

    #[test]
    fn inline_case_insensitive_flag() {
        assert!(m("(?i)hello", "HELLO"));
        assert!(m("(?i)hello", "Hello"));
        assert!(m("(?i)[a-z]+", "ABC"));
        assert!(!m("hello", "HELLO"));
    }

    #[test]
    fn scoped_case_insensitive_flag_applies_globally() {
        assert!(m("(?i:foo)bar", "FOObar"));
        // documented simplification: (?i:) turns on CI for the whole pattern
        assert!(m("(?i:foo)bar", "FOOBAR"));
    }

    // ----- realistic Cypher predicates -------------------------------------

    #[test]
    fn email_like_pattern() {
        let pat = "[\\w.]+@[\\w.]+";
        assert!(m(pat, "alice@example.com"));
        assert!(!m(pat, "not-an-email"));
    }

    #[test]
    fn case_insensitive_prefix() {
        assert!(m("(?i)alice.*", "ALICE Smith"));
        assert!(!m("(?i)alice.*", "Bob"));
    }

    // ----- errors ----------------------------------------------------------

    #[test]
    fn invalid_patterns_report_syntax_error() {
        assert!(matches!(Regex::compile("(abc"), Err(RegexError::Syntax(_))));
        assert!(matches!(Regex::compile("[a-"), Err(RegexError::Syntax(_))));
        assert!(matches!(Regex::compile("*abc"), Err(RegexError::Syntax(_))));
        assert!(matches!(
            Regex::compile("[z-a]"),
            Err(RegexError::Syntax(_))
        ));
        assert!(matches!(Regex::compile("a\\"), Err(RegexError::Syntax(_))));
    }

    #[test]
    fn catastrophic_backtracking_is_bounded() {
        // The classic exponential blow-up: matching `(a+)+$` against a long
        // run of `a` followed by a non-matching char. The budget must catch
        // it instead of hanging.
        let pat = "(a+)+b";
        let input = "a".repeat(40); // no trailing 'b' → forces full backtrack
        match full_match(pat, &input) {
            Ok(false) => {}                   // engine was fast enough to prove no-match
            Err(RegexError::Complexity) => {} // or bailed out on the budget
            other => panic!("expected bounded result, got {other:?}"),
        }
    }

    #[test]
    fn zero_width_repeat_terminates() {
        // `(a?)*` can match the empty string infinitely many ways; the
        // zero-width guard must terminate.
        assert!(m("(a?)*", "aaa"));
        assert!(m("(a?)*", ""));
        assert!(m("(.*)*", "abc"));
    }

    #[test]
    fn a_long_string_matches_without_deep_recursion() {
        // Runs on a 2 MiB stack, like a server worker: the old backtracking
        // matcher recursed per character and overflowed it.
        let input = format!("{}needle{}", "a".repeat(200_000), "b".repeat(200_000));
        let found = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(move || {
                (
                    full_match(".*needle.*", &input),
                    full_match("[ab]*", &input),
                )
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(found, (Ok(true), Ok(false)));
    }

    #[test]
    fn groups_nest_up_to_the_limit() {
        let nested = |n: usize| format!("{}a{}", "(".repeat(n), ")".repeat(n));
        assert!(m(&nested(MAX_GROUP_DEPTH), "a"));
        assert!(matches!(
            Regex::compile(&nested(MAX_GROUP_DEPTH + 1)),
            Err(RegexError::Syntax(_))
        ));
    }

    #[test]
    fn a_pattern_too_large_to_compile_is_refused() {
        assert!(matches!(
            Regex::compile("((a{1000}){1000}){1000}"),
            Err(RegexError::Complexity)
        ));
    }
}
