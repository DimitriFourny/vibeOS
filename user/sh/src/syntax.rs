//! The shell language: lexer and parser (pure: no I/O). A text is parsed once into a tree
//! ([`List`]) that the shell then runs as often as it likes (a loop never re-parses).
//!
//! ```text
//! program   := list
//! list      := { and_or (';' | '&' | newline) } [and_or]       blank lines are fine
//! and_or    := pipeline { ('&&' | '||') linebreak pipeline }
//! pipeline  := ['!'] command { '|' linebreak command }        (at most PIPELINE_MAX commands)
//! command   := compound { redirection }
//!            | NAME '(' ')' linebreak compound { redirection }  a function definition
//!            | { NAME=word | redirection } [ word { word | redirection } ]
//! compound  := '{' list '}'
//!            | 'if' list 'then' list { 'elif' list 'then' list } [ 'else' list ] 'fi'
//!            | ('while' | 'until') list 'do' list 'done'
//!            | 'for' NAME [ linebreak 'in' { word } ] (';' | newline) linebreak 'do' list 'done'
//!            | 'case' word linebreak 'in' linebreak
//!                 { ['('] word { '|' word } ')' list [';;'] linebreak } 'esac'
//! redirection := ('>' | '>>' | '<') word | ('<<' | '<<-') word      (here-document)
//! word      := { plain | 'single' | "double" | \c | expansion }
//! expansion := $NAME | ${NAME} | ${NAME op word} | ${#NAME} | $DIGIT | ${DIGITS}
//!            | $? | $# | $@ | $* | $$ | $! | $(list) | `list` | $((arithmetic))
//! op        := :- | := | :+ | :? | # | ## | % | %%
//! ```
//!
//! * Reserved words (`if then elif else fi while until for in do done case esac { } !`) are
//!   reserved only where a command starts (and `in` after `for NAME` / `case WORD`): elsewhere
//!   they are ordinary words (`echo if done`).
//! * Quoting: `'...'` is literal; `"..."` groups and expands `$`, `` ` ``; inside it `\`
//!   escapes only `$`, `` ` ``, `"`, `\` and a newline (POSIX). Outside quotes `\` takes the next
//!   character literally; `\` + newline continues the line; a `\` ending the text is nothing.
//! * `#` at the start of a word starts a comment to the end of the line.
//! * There is one output stream per program: `2>` is refused with an explanation rather than
//!   being read as the word `2` and a redirection. Subshells `( ... )` are refused too.
//! * Positional parameters (the list is an input of expansion: `$0`, then the arguments):
//!   `$0`..`$9` (one digit: `$10` is `$1` then `0`), `${10}` and up, `$#` their count. Like a
//!   variable, `$1` is one word, never split nor a pattern, and vanishes unquoted when empty
//!   (or unset). `$@` (quoted or not) makes one word per argument, exactly as given (empty
//!   ones too), text around it joining the first and the last; no arguments, no word (`"$@"`
//!   included). `$*` and `"$*"` are the arguments joined by single spaces, one word. Where one
//!   word is needed (`NAME=$@`, `> $@`), `$@` is `$*`.
//! * An **unquoted** `$(...)` (or `` `...` ``) is split into words at spaces, tabs and
//!   newlines; `"$(...)"` is one word; substituted text is never a filename pattern. Nothing
//!   else is ever split (see [`crate::expand`]).
//! * Here-documents: the lines after the command, up to a line holding only the end word
//!   (`<<-`: leading tabs removed from each line). Quoting any part of the end word (`<<'EOF'`)
//!   keeps the body literal; otherwise `$` and `` ` `` expand in it and `\` escapes `$`, `` ` ``,
//!   `\` and a newline.
//!
//! Errors are values; hostile input (unbalanced quotes, operators in a row, megabytes of
//! text, thousands of `|`, deep nesting) gives an [`Error`], never a panic, in time linear in
//! its length (nesting is bounded by [`DEPTH_MAX`]).

use alloc::boxed::Box;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::OnceCell;
use core::fmt;

use crate::arith::{Arith, BinOp, UnOp};
pub use crate::expand::Expanded;

/// Most commands in one pipeline (each is a process with two streams).
pub const PIPELINE_MAX: usize = 16;
/// Longest text parsed at once (a line, a `-c` argument or a script).
pub const TEXT_MAX: usize = 1 << 20;
/// Deepest nesting of compound commands, substitutions, `${...}` and arithmetic parentheses.
pub const DEPTH_MAX: usize = 64;

/// A sequence of and-or lists (a script, a body).
pub type List = Vec<AndOr>;

/// A piece of a word.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Part {
    /// Text; `quoted` when it came from quotes or a `\` escape (no globbing, never removed).
    Lit { text: String, quoted: bool },
    /// `$NAME`, `${NAME}`; `quoted` inside double quotes.
    Var { name: String, quoted: bool },
    /// `$?`.
    Status,
    /// `$0`..`$9`, `${N}`: positional parameter `n` (`$0` is the script's name).
    Arg { n: usize, quoted: bool },
    /// `$#`.
    ArgCount,
    /// `$@`: one word per argument (unquoted, an empty one vanishes).
    Args { quoted: bool },
    /// `$*`: the arguments joined by spaces.
    ArgsJoined { quoted: bool },
    /// `$$`: the shell's process id.
    Pid,
    /// `$!`: the last background job's process id.
    LastJob,
    /// `~` at the start of a word (or after `=` and `:` in an assignment): `$HOME`, never
    /// split nor a pattern.
    Home,
    /// `${NAME op word}`, `${#NAME}`.
    Param(Box<Param>),
    /// `$(...)`, `` `...` ``.
    Subst { body: Rc<List>, quoted: bool },
    /// `$((...))`.
    Arith { expr: Rc<Arith>, quoted: bool },
}

/// What `${...}` names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParamName {
    Var(String),
    Arg(usize),
    /// `${@...}` (`false`), `${*...}` (`true`: joined into one word).
    All(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParamOp {
    /// `${#NAME}`: the length in characters.
    Length,
    /// `${NAME:-word}`: the word if unset or empty (`${NAME-word}`: if unset).
    Default,
    /// `${NAME:=word}`, `${NAME=word}`: the same, and assigns it.
    Assign,
    /// `${NAME:+word}`: the word if set and not empty, else nothing (`${NAME+word}`: if set).
    Alternate,
    /// `${NAME:?word}`, `${NAME?word}`: an error (the word, or a standard message) if unset
    /// or empty (if unset).
    Error,
    /// `${NAME#pat}`, `${NAME##pat}`: without the shortest / longest matching prefix.
    Prefix { longest: bool },
    /// `${NAME%pat}`, `${NAME%%pat}`: without the shortest / longest matching suffix.
    Suffix { longest: bool },
    /// `${NAME/pat/rep}` (first match), `${NAME//pat/rep}` (all), `${NAME/#pat/rep}` (at the
    /// start), `${NAME/%pat/rep}` (at the end): the longest match is replaced.
    Replace { all: bool, anchor: Anchor },
    /// `${NAME^^}`, `${NAME,,}` (all), `${NAME^}`, `${NAME,}` (the first character).
    Case { upper: bool, all: bool },
    /// `${NAME:offset}`, `${NAME:offset:length}` (in characters; arithmetic; a negative
    /// offset counts from the end, a negative length stops that far from the end).
    Slice,
}

/// Where `${NAME/pat/rep}` may match.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Anchor {
    Any,
    Start,
    End,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Param {
    pub name: ParamName,
    pub op: ParamOp,
    /// The word, or the pattern (`#`, `%`, `/`).
    pub word: Word,
    /// `/`: the replacement.
    pub rep: Word,
    /// `:offset:length`.
    pub slice: Option<Box<(Arith, Option<Arith>)>>,
    /// The `:` forms of `-`, `=`, `+`, `?`: an empty value counts as unset.
    pub null: bool,
    /// Inside double quotes.
    pub quoted: bool,
}

/// A word before expansion (see [`crate::expand`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Word {
    pub parts: Vec<Part>,
}

impl Word {
    fn push_char(&mut self, c: char, quoted: bool) {
        let mut b = [0u8; 4];
        self.push_str(c.encode_utf8(&mut b), quoted);
    }

    fn push_str(&mut self, s: &str, quoted: bool) {
        if let Some(Part::Lit { text, quoted: q }) = self.parts.last_mut()
            && *q == quoted
        {
            text.push_str(s);
            return;
        }
        self.parts.push(Part::Lit {
            text: String::from(s),
            quoted,
        });
    }

    /// A quoted empty part (`""`, `''`): the word exists even if empty.
    fn mark_quoted(&mut self) {
        if !matches!(self.parts.last(), Some(Part::Lit { quoted: true, .. })) {
            self.parts.push(Part::Lit {
                text: String::new(),
                quoted: true,
            });
        }
    }

    /// The text when the word has no expansions and no quoting (for keywords, assignments).
    pub fn plain(&self) -> Option<&str> {
        match self.parts.as_slice() {
            [
                Part::Lit {
                    text,
                    quoted: false,
                },
            ] => Some(text),
            _ => None,
        }
    }

    /// A word that is this text, quoted (never split, never a pattern).
    pub fn quoted(text: String) -> Word {
        Word {
            parts: alloc::vec![Part::Lit { text, quoted: true }],
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RedirKind {
    /// `> file`: create or truncate.
    Out,
    /// `>> file`: create or append.
    Append,
    /// `< file`: read.
    In,
    /// `<<WORD`: a here-document (the body is in [`Redir::here`]).
    Here,
    /// `<<< word`: the word and a newline as the input.
    HereString,
    /// `2> file`: the error stream, create or truncate.
    ErrOut,
    /// `2>> file`: the error stream, create or append.
    ErrAppend,
    /// `&> file`: both streams, create or truncate (`> file 2>&1`).
    BothOut,
    /// `&>> file`: both streams, create or append.
    BothAppend,
    /// `2>&1`: the error stream goes where the output goes now (no file name; `|&` adds
    /// it after the command's own redirections).
    ErrToOut,
    /// `>&2`, `1>&2`: the output goes where the error stream goes now (no file name).
    OutToErr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Redir {
    pub kind: RedirKind,
    /// The file name (empty for a here-document).
    pub target: Word,
    /// A here-document's body, set once its lines have been read (they follow the line
    /// that holds the command).
    pub here: Option<Rc<OnceCell<Word>>>,
}

/// A command: a simple one (`assigns`, `words`) or a compound one, with its redirections.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Command {
    /// `NAME=value` words before the command name (`NAME+=value`: the name ends with `+`,
    /// the value is appended).
    pub assigns: Vec<(String, Word)>,
    pub words: Vec<Word>,
    pub redirs: Vec<Redir>,
    /// A compound command or a function definition (then `assigns` and `words` are empty).
    pub compound: Option<Box<Compound>>,
    /// The line it starts on (1-based).
    pub line: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Compound {
    pub kind: Kind,
    /// Its text, as written.
    pub src: Source,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// `{ list; }`.
    Group(List),
    /// `if c; then b; elif c; then b; else b; fi`: the (condition, body) arms, the else body.
    If {
        arms: Vec<(List, List)>,
        otherwise: Option<List>,
    },
    /// `while c; do b; done`, `until c; do b; done`.
    Loop { cond: List, body: List, until: bool },
    /// `for NAME in words; do b; done` (`words` `None`: the positional parameters).
    For {
        name: String,
        words: Option<Vec<Word>>,
        body: List,
    },
    /// `case word in pat|pat) list;; esac`.
    Case { word: Word, arms: Vec<CaseArm> },
    /// `name() compound`: defines a function.
    Function(Rc<Function>),
    /// `((expression))`: status 0 if it is not zero.
    Arith(Arith),
    /// `for ((init; cond; step)); do b; done` (a missing condition is true).
    ArithFor {
        init: Option<Arith>,
        cond: Option<Arith>,
        step: Option<Arith>,
        body: List,
    },
    /// `[[ expression ]]`: its words, unexpanded (see [`crate::cond`]).
    Test(Vec<Word>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaseArm {
    pub patterns: Vec<Word>,
    pub body: List,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Function {
    pub name: String,
    /// A compound command (with its redirections).
    pub body: Command,
}

/// A piece of the parsed text (shared, not copied).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Source {
    text: Rc<str>,
    start: u32,
    end: u32,
}

impl Source {
    pub fn as_str(&self) -> &str {
        self.text
            .get(self.start as usize..self.end as usize)
            .unwrap_or("")
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Pipeline {
    /// One or more (at most [`PIPELINE_MAX`]).
    pub commands: Vec<Command>,
    /// `! pipeline`: the status is negated.
    pub bang: bool,
    /// `time pipeline`: the elapsed real time is printed after it.
    pub time: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Connector {
    /// `&&`: run if the previous status is 0.
    And,
    /// `||`: run if it is not.
    Or,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AndOr {
    pub first: Pipeline,
    pub rest: Vec<(Connector, Pipeline)>,
    /// Ended by `&`.
    pub background: bool,
}

/// What [`parse`] found wrong.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A `'`, `"` or `` ` `` is not closed.
    UnterminatedQuote,
    /// `${` without `}` or with something other than a name and an operator inside.
    BadSubstitution,
    /// An operator with no command on one side (the operator).
    Missing(&'static str),
    /// A redirection without a file name (the operator).
    NoTarget(&'static str),
    /// `3>`, `2<`, `1<`...: a stream number other than 0 for input, 1 and 2 for output
    /// (the number, the operator).
    NumberedRedirection(u32, char),
    /// `>&3`, `<&0`, `2>&-`...: a duplication other than `2>&1` and `>&2`.
    Duplication,
    /// More than [`PIPELINE_MAX`] commands in a pipeline.
    PipelineTooLong,
    /// More than [`TEXT_MAX`] bytes.
    TooLong,
    /// Something else was expected: (what, what came).
    Expected(&'static str, &'static str),
    /// A token that cannot be where it is.
    Unexpected(&'static str),
    /// `( ... )`.
    Subshell,
    /// Nesting deeper than [`DEPTH_MAX`].
    TooDeep,
    /// The text ended before a here-document's end line.
    HereDoc,
    /// `$((...))` is not a valid expression (why).
    Arith(&'static str),
    /// A bash construct the shell does not have (the whole message: what, and what to use).
    Unsupported(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Error::UnterminatedQuote => f.write_str("unterminated quote"),
            Error::BadSubstitution => f.write_str("bad ${...} substitution"),
            Error::Missing(op) => write!(f, "syntax error: missing command around '{op}'"),
            Error::NoTarget(op) => write!(f, "syntax error: '{op}' needs a file name"),
            Error::NumberedRedirection(fd, op) => write!(
                f,
                "syntax error: {fd}{op} is not supported: the streams are 0 (input), 1 \
                 (output) and 2 (errors)"
            ),
            Error::Duplication => {
                f.write_str("syntax error: of N>&M and <&N, only 2>&1 and >&2 (1>&2) are supported")
            }
            Error::PipelineTooLong => write!(f, "pipeline longer than {PIPELINE_MAX} commands"),
            Error::TooLong => write!(f, "input longer than {TEXT_MAX} bytes"),
            Error::Expected(want, got) => write!(f, "syntax error: expected {want}, found {got}"),
            Error::Unexpected(t) => write!(f, "syntax error: unexpected {t}"),
            Error::Subshell => {
                f.write_str("subshells ( ... ) are not supported: use { ...; } or sh -c '...'")
            }
            Error::TooDeep => write!(f, "nested deeper than {DEPTH_MAX} levels"),
            Error::HereDoc => f.write_str("here-document has no end line"),
            Error::Arith(why) => write!(f, "arithmetic syntax error: {why}"),
            Error::Unsupported(m) => f.write_str(m),
        }
    }
}

pub const NO_ARRAYS: &str = "arrays (NAME=(...), ${NAME[i]}) are not supported: use a \
     list in one string and `for x in $(...)`, or positional parameters (set -- a b c; \"$@\")";
pub const NO_PROCESS_SUBST: &str = "process substitution <(...) and >(...) is not supported: \
     use a pipe (cmd | ...) or a temporary file (t=$(mktemp); cmd > $t; ...; rm $t)";
pub const NO_INDIRECT: &str = "${!NAME} (indirection) is not supported";
pub const NO_FALLTHROUGH: &str = "case's ;& and ;;& (fall through, test the next \
     patterns) are not supported: end each arm with ;;, list several patterns in one arm \
     (a|b)";

pub const NO_REGEX: &str = "[[ ... =~ ... ]] (regular expressions) is not supported: use \
     == with a pattern (*, ?, [...]), case, or grep";

/// An [`Error`] with where it was found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub error: Error,
    /// The line (1-based).
    pub line: u32,
    /// The text ended too early: more lines would complete it (an interactive shell asks
    /// for them).
    pub incomplete: bool,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        self.error.fmt(f)
    }
}

/// Parses a line, a `-c` argument or a whole script.
pub fn parse(text: &str) -> Result<List, Error> {
    parse_script(text).map_err(|e| e.error)
}

/// [`parse`], saying where an error is and whether the text is only incomplete.
pub fn parse_script(text: &str) -> Result<List, ParseError> {
    parse_at(text, 1).map(|(l, _)| l)
}

/// Parses `text` whose first line is line `line` of a script.
pub fn parse_at(text: &str, line: u32) -> Result<(List, Edits), ParseError> {
    if text.len() > TEXT_MAX {
        return Err(ParseError {
            error: Error::TooLong,
            line,
            incomplete: false,
        });
    }
    let mut p = P::new(text, line, 0);
    match p.program() {
        Ok(l) => Ok((l, p.edits)),
        Err(error) => Err(ParseError {
            error,
            line: p.peeked.as_ref().map_or(p.line, |t| t.line),
            incomplete: p.incomplete,
        }),
    }
}

/// An arithmetic expression on its own (a variable's value used in `$((...))`).
pub fn parse_arith(text: &str) -> Result<Arith, Error> {
    let mut p = P::new(text, 1, 0);
    let e = if matches!(p.a_peek()?, A::Bad) && p.pos >= p.b.len() {
        Arith::Num(0)
    } else {
        p.a_comma()?
    };
    match p.a_next()? {
        A::Bad if p.pos >= p.b.len() => Ok(e),
        _ => Err(Error::Arith("unexpected token")),
    }
}

/// How to write a multi-line command on one line (what the interactive shell keeps in its
/// history): newlines that separate commands become `; `, the others spaces, comments and
/// `\`-newlines go. Text holding a here-document is kept as it is.
#[derive(Clone, Debug, Default)]
pub struct Edits {
    /// (start, end, replacement) byte ranges, in order.
    edits: Vec<(usize, usize, &'static str)>,
    keep: bool,
}

/// One line for the history (see [`Edits`]).
pub fn history_line(text: &str) -> String {
    let Ok((_, e)) = parse_at(text, 1) else {
        return String::from(text);
    };
    if e.keep || !text.contains('\n') {
        return String::from(text);
    }
    let mut out = String::new();
    let mut at = 0;
    let mut edits = e.edits;
    edits.sort_unstable_by_key(|e| e.0);
    let mut trim = false;
    for (s, end, r) in edits {
        if s < at {
            continue;
        }
        let chunk = &text[at..s];
        out.push_str(if trim {
            chunk.trim_start_matches([' ', '\t'])
        } else {
            chunk
        });
        trim = r.ends_with(' ') || (trim && chunk.trim().is_empty());
        if r == "; " {
            // `a ; b` reads oddly: drop blanks before the separator.
            while out.ends_with([' ', '\t']) {
                out.pop();
            }
        }
        if !(r == " " && out.ends_with([' ', '\t'])) {
            out.push_str(r);
        }
        at = end;
    }
    let rest = &text[at..];
    out.push_str(if trim {
        rest.trim_start_matches([' ', '\t'])
    } else {
        rest
    });
    String::from(out.trim())
}

/// A valid variable name.
pub fn valid_name(s: &str) -> bool {
    let mut it = s.chars();
    it.next().is_some_and(is_name_start) && it.all(is_name)
}

/// A valid function name: a variable name, `-` allowed after the first character.
pub fn valid_function_name(s: &str) -> bool {
    let mut it = s.chars();
    it.next().is_some_and(is_name_start) && it.all(|c| is_name(c) || c == '-')
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

fn is_name(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

/// Reserved words, as error messages name them.
const KEYWORDS: &[(&str, &str)] = &[
    ("if", "'if'"),
    ("then", "'then'"),
    ("elif", "'elif'"),
    ("else", "'else'"),
    ("fi", "'fi'"),
    ("while", "'while'"),
    ("until", "'until'"),
    ("for", "'for'"),
    ("do", "'do'"),
    ("done", "'done'"),
    ("case", "'case'"),
    ("esac", "'esac'"),
    ("{", "'{'"),
    ("}", "'}'"),
    ("!", "'!'"),
    ("time", "'time'"),
    ("in", "'in'"),
];

/// Words that end a list (where a command could start).
fn closing(w: &str) -> bool {
    matches!(
        w,
        "then" | "elif" | "else" | "fi" | "do" | "done" | "esac" | "}"
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Pipe,
    And,
    Or,
    Amp,
    Semi,
    DSemi,
    Out,
    Append,
    In,
    Here {
        strip: bool,
    },
    /// `<<<`.
    HereString,
    LParen,
    RParen,
    /// `|&`: `2>&1 |`.
    PipeBoth,
    /// A redirection of the error stream (or of both): `2>`, `2>>`, `&>`, `&>>`, `2>&1`,
    /// `>&2`.
    Redir(RedirKind),
}

impl Op {
    fn text(self) -> &'static str {
        match self {
            Op::Pipe => "|",
            Op::And => "&&",
            Op::Or => "||",
            Op::Amp => "&",
            Op::Semi => ";",
            Op::DSemi => ";;",
            Op::Out => ">",
            Op::Append => ">>",
            Op::In => "<",
            Op::Here { strip: false } => "<<",
            Op::Here { strip: true } => "<<-",
            Op::HereString => "<<<",
            Op::LParen => "(",
            Op::RParen => ")",
            Op::PipeBoth => "|&",
            Op::Redir(k) => match k {
                RedirKind::ErrOut => "2>",
                RedirKind::ErrAppend => "2>>",
                RedirKind::BothOut => "&>",
                RedirKind::BothAppend => "&>>",
                RedirKind::ErrToOut => "2>&1",
                _ => ">&2",
            },
        }
    }

    /// The operator starts a redirection.
    fn is_redir(self) -> bool {
        matches!(
            self,
            Op::Out | Op::Append | Op::In | Op::Here { .. } | Op::HereString | Op::Redir(_)
        )
    }

    fn quoted(self) -> &'static str {
        match self {
            Op::Pipe => "'|'",
            Op::And => "'&&'",
            Op::Or => "'||'",
            Op::Amp => "'&'",
            Op::Semi => "';'",
            Op::DSemi => "';;'",
            Op::Out => "'>'",
            Op::Append => "'>>'",
            Op::In => "'<'",
            Op::Here { .. } => "'<<'",
            Op::HereString => "'<<<'",
            Op::LParen => "'('",
            Op::RParen => "')'",
            Op::PipeBoth => "'|&'",
            Op::Redir(_) => "a redirection",
        }
    }
}

#[derive(Debug)]
enum K {
    Word(Word),
    Op(Op),
    Newline,
    Eof,
}

#[derive(Debug)]
struct Tok {
    kind: K,
    line: u32,
    start: usize,
    end: usize,
}

impl Tok {
    /// The reserved word this token is, if it is one (unquoted, alone).
    fn keyword(&self) -> Option<&str> {
        match &self.kind {
            K::Word(w) => w.plain().filter(|t| KEYWORDS.iter().any(|k| k.0 == *t)),
            _ => None,
        }
    }

    fn describe(&self) -> &'static str {
        match &self.kind {
            K::Eof => "end of input",
            K::Newline => "newline",
            K::Op(o) => o.quoted(),
            K::Word(w) => w
                .plain()
                .and_then(|t| KEYWORDS.iter().find(|k| k.0 == t))
                .map_or("a word", |k| k.1),
        }
    }
}

struct PendingHere {
    delim: String,
    strip: bool,
    quoted: bool,
    slot: Rc<OnceCell<Word>>,
}

/// Arithmetic tokens.
#[derive(Debug)]
enum A {
    Num(i64),
    Name(String),
    Word(Word),
    /// `BASE#$expansion`.
    Based(u32, Word),
    Op(&'static str),
    /// Anything that cannot be in an expression (end of text, `;`, `}`...).
    Bad,
}

/// Longest first.
const ARITH_OPS: &[&str] = &[
    "<<=", ">>=", "**", "<<", ">>", "<=", ">=", "==", "!=", "&&", "||", "++", "--", "+=", "-=",
    "*=", "/=", "%=", "&=", "|=", "^=", "+", "-", "*", "/", "%", "<", ">", "&", "|", "^", "~", "!",
    "?", ":", "=", "(", ")", ",",
];

struct P<'a> {
    s: &'a str,
    b: &'a [u8],
    rc: Rc<str>,
    pos: usize,
    line: u32,
    peeked: Option<Tok>,
    /// End offset of the last token taken.
    last_end: usize,
    here: Vec<PendingHere>,
    depth: usize,
    /// The error came from the end of the text.
    incomplete: bool,
    edits: Edits,
    apeek: Option<A>,
    /// What brace expansion may still make in this text (see [`BRACE_BUDGET`]).
    brace_budget: usize,
}

impl<'a> P<'a> {
    fn new(s: &'a str, line: u32, depth: usize) -> P<'a> {
        P {
            s,
            b: s.as_bytes(),
            rc: Rc::from(s),
            pos: 0,
            line,
            peeked: None,
            last_end: 0,
            here: Vec::new(),
            depth,
            incomplete: false,
            edits: Edits::default(),
            apeek: None,
            brace_budget: BRACE_BUDGET,
        }
    }

    fn enter(&mut self) -> Result<(), Error> {
        self.depth += 1;
        if self.depth > DEPTH_MAX {
            return Err(Error::TooDeep);
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    /// The end of the text was reached while `e` was being read.
    fn eof(&mut self, e: Error) -> Error {
        self.incomplete = true;
        e
    }

    // ---- lexer ---------------------------------------------------------------------------

    fn byte(&self) -> Option<u8> {
        self.b.get(self.pos).copied()
    }

    fn byte_at(&self, k: usize) -> Option<u8> {
        self.b.get(self.pos + k).copied()
    }

    fn lex(&mut self) -> Result<Tok, Error> {
        loop {
            if let Some(t) = self.lex1()? {
                return Ok(t);
            }
        }
    }

    /// One token; `None` for a redirection that does nothing (`1>&1`, `2>&2`) and for `0`
    /// and `1` before `<` and `>` (the operator alone is the next token).
    fn lex1(&mut self) -> Result<Option<Tok>, Error> {
        loop {
            while matches!(self.byte(), Some(b' ' | b'\t' | b'\r')) {
                self.pos += 1;
            }
            match (self.byte(), self.byte_at(1)) {
                (Some(b'\\'), Some(b'\n')) => {
                    self.edits.edits.push((self.pos, self.pos + 2, " "));
                    self.pos += 2;
                    self.line += 1;
                }
                (Some(b'#'), _) => {
                    let start = self.pos;
                    while self.byte().is_some_and(|c| c != b'\n') {
                        self.pos += 1;
                    }
                    self.edits.edits.push((start, self.pos, ""));
                }
                _ => break,
            }
        }
        let (start, line) = (self.pos, self.line);
        let tok = |kind, end| Tok {
            kind,
            line,
            start,
            end,
        };
        let Some(c) = self.byte() else {
            self.read_heres()?;
            return Ok(Some(tok(K::Eof, start)));
        };
        let two = self.byte_at(1);
        let (op, n) = match (c, two) {
            (b'\n', _) => {
                self.pos += 1;
                self.line += 1;
                // Not a separator unless the parser says so.
                self.edits.edits.push((start, start + 1, " "));
                self.read_heres()?;
                return Ok(Some(tok(K::Newline, start + 1)));
            }
            (b'|', Some(b'|')) => (Op::Or, 2),
            (b'|', Some(b'&')) => (Op::PipeBoth, 2),
            (b'|', _) => (Op::Pipe, 1),
            (b'&', Some(b'&')) => (Op::And, 2),
            (b'&', Some(b'>')) if self.byte_at(2) == Some(b'>') => {
                (Op::Redir(RedirKind::BothAppend), 3)
            }
            (b'&', Some(b'>')) => (Op::Redir(RedirKind::BothOut), 2),
            (b'&', _) => (Op::Amp, 1),
            (b'>' | b'<', Some(b'(')) => return Err(Error::Unsupported(NO_PROCESS_SUBST)),
            (b'>' | b'<', Some(b'&')) => {
                self.pos += 2;
                return self.duplicate(c == b'>', 1, start, line);
            }
            (b';', Some(b';')) if self.byte_at(2) == Some(b'&') => {
                return Err(Error::Unsupported(NO_FALLTHROUGH));
            }
            (b';', Some(b'&')) => return Err(Error::Unsupported(NO_FALLTHROUGH)),
            (b';', Some(b';')) => (Op::DSemi, 2),
            (b';', _) => (Op::Semi, 1),
            (b'>', Some(b'>')) => (Op::Append, 2),
            (b'>', _) => (Op::Out, 1),
            (b'<', Some(b'<')) if self.byte_at(2) == Some(b'<') => (Op::HereString, 3),
            (b'<', Some(b'<')) if self.byte_at(2) == Some(b'-') => (Op::Here { strip: true }, 3),
            (b'<', Some(b'<')) => (Op::Here { strip: false }, 2),
            (b'<', _) => (Op::In, 1),
            (b'(', _) => (Op::LParen, 1),
            (b')', _) => (Op::RParen, 1),
            _ => {
                if c.is_ascii_digit() {
                    let mut k = self.pos;
                    while self.b.get(k).is_some_and(u8::is_ascii_digit) {
                        k += 1;
                    }
                    if matches!(self.b.get(k), Some(b'<' | b'>')) {
                        let fd = self.s[self.pos..k].parse().unwrap_or(u32::MAX);
                        self.pos = k;
                        return self.numbered(fd, start, line);
                    }
                }
                let w = self.word()?;
                return Ok(Some(tok(K::Word(w), self.pos)));
            }
        };
        self.pos += n;
        Ok(Some(tok(K::Op(op), self.pos)))
    }

    /// `N` taken, at its `<` or `>`: `0<` and `1>` are `<` and `>`, `2>` and `2>>` the error
    /// stream's; any other is refused, naming it.
    fn numbered(&mut self, fd: u32, start: usize, line: u32) -> Result<Option<Tok>, Error> {
        let out = self.byte() == Some(b'>');
        let kind = match (fd, out, self.byte_at(1)) {
            (1 | 2, true, Some(b'&')) => {
                self.pos += 2;
                return self.duplicate(true, fd, start, line);
            }
            (0, false, _) | (1, true, _) => return Ok(None),
            (2, true, Some(b'>')) => {
                self.pos += 2;
                RedirKind::ErrAppend
            }
            (2, true, _) => {
                self.pos += 1;
                RedirKind::ErrOut
            }
            _ => return Err(Error::NumberedRedirection(fd, if out { '>' } else { '<' })),
        };
        Ok(Some(Tok {
            kind: K::Op(Op::Redir(kind)),
            line,
            start,
            end: self.pos,
        }))
    }

    /// After `>&` or `<&` (`from` the stream before them, 1 without one): `2>&1` and `>&2`
    /// (`1>&2`); `1>&1` and `2>&2` do nothing; any other is refused.
    fn duplicate(
        &mut self,
        out: bool,
        from: u32,
        start: usize,
        line: u32,
    ) -> Result<Option<Tok>, Error> {
        let to = self.byte();
        let ends = self.byte_at(1).is_none_or(|c| {
            matches!(
                c,
                b' ' | b'\t' | b'\r' | b'\n' | b'|' | b'&' | b';' | b'<' | b'>' | b'(' | b')'
            )
        });
        let kind = match (out, from, to) {
            (true, 1, Some(b'1')) | (true, 2, Some(b'2')) if ends => None,
            (true, 2, Some(b'1')) if ends => Some(RedirKind::ErrToOut),
            (true, 1, Some(b'2')) if ends => Some(RedirKind::OutToErr),
            _ => return Err(Error::Duplication),
        };
        self.pos += 1;
        Ok(kind.map(|k| Tok {
            kind: K::Op(Op::Redir(k)),
            line,
            start,
            end: self.pos,
        }))
    }

    /// An unquoted word, from a byte that starts one.
    fn word(&mut self) -> Result<Word, Error> {
        let mut w = Word::default();
        while let Some(c) = self.byte() {
            match c {
                b' ' | b'\t' | b'\r' | b'\n' | b'|' | b'&' | b';' | b'<' | b'>' | b'(' | b')' => {
                    break;
                }
                b'\'' => {
                    self.pos += 1;
                    w.mark_quoted();
                    let start = self.pos;
                    let Some(k) = self.b[start..].iter().position(|&b| b == b'\'') else {
                        self.pos = self.b.len();
                        return Err(self.eof(Error::UnterminatedQuote));
                    };
                    let text = &self.s[start..start + k];
                    self.line += text.bytes().filter(|&b| b == b'\n').count() as u32;
                    w.push_str(text, true);
                    self.pos = start + k + 1;
                }
                b'"' => {
                    self.pos += 1;
                    self.dquote(&mut w)?;
                }
                b'\\' => match self.byte_at(1) {
                    Some(b'\n') => {
                        self.edits.edits.push((self.pos, self.pos + 2, ""));
                        self.pos += 2;
                        self.line += 1;
                    }
                    Some(_) => {
                        self.pos += 1;
                        let ch = self.char();
                        w.push_char(ch, true);
                    }
                    // A trailing backslash: nothing (as the shell always did).
                    None => {
                        self.pos += 1;
                        w.mark_quoted();
                    }
                },
                b'$' => {
                    self.pos += 1;
                    self.dollar(&mut w, false)?;
                }
                b'`' => {
                    self.pos += 1;
                    self.backquote(&mut w, false)?;
                }
                _ => {
                    let start = self.pos;
                    while self.byte().is_some_and(|c| {
                        !matches!(
                            c,
                            b' ' | b'\t'
                                | b'\r'
                                | b'\n'
                                | b'|'
                                | b'&'
                                | b';'
                                | b'<'
                                | b'>'
                                | b'('
                                | b')'
                                | b'\''
                                | b'"'
                                | b'\\'
                                | b'$'
                                | b'`'
                        )
                    }) {
                        self.pos += 1;
                    }
                    w.push_str(&self.s[start..self.pos], false);
                }
            }
        }
        Ok(w)
    }

    /// Takes the character at `pos` (whole, UTF-8).
    fn char(&mut self) -> char {
        let c = self.s[self.pos..].chars().next().unwrap_or('\0');
        self.pos += c.len_utf8();
        if c == '\n' {
            self.line += 1;
        }
        c
    }

    /// The inside of `"..."` (after the opening quote).
    fn dquote(&mut self, w: &mut Word) -> Result<(), Error> {
        let start = w.parts.len();
        w.mark_quoted();
        loop {
            let Some(c) = self.byte() else {
                return Err(self.eof(Error::UnterminatedQuote));
            };
            match c {
                b'"' => {
                    self.pos += 1;
                    // `"$@"` alone in its quotes: with no arguments it makes no word, so the
                    // empty quoted text that marks the quotes goes.
                    // So does `"${@:2}"`, `"${@#x}"`...
                    if let [Part::Lit { text, .. }, last] = &w.parts[start..]
                        && text.is_empty()
                        && match last {
                            Part::Args { .. } => true,
                            Part::Param(p) => p.name == ParamName::All(false),
                            _ => false,
                        }
                    {
                        w.parts.remove(start);
                    }
                    return Ok(());
                }
                b'\\' => match self.byte_at(1) {
                    Some(b'$' | b'`' | b'"' | b'\\') => {
                        w.push_char(self.b[self.pos + 1] as char, true);
                        self.pos += 2;
                    }
                    Some(b'\n') => {
                        self.pos += 2;
                        self.line += 1;
                    }
                    Some(_) => {
                        w.push_char('\\', true);
                        self.pos += 1;
                    }
                    None => {
                        self.pos += 1;
                        return Err(self.eof(Error::UnterminatedQuote));
                    }
                },
                b'$' => {
                    self.pos += 1;
                    self.dollar(w, true)?;
                }
                b'`' => {
                    self.pos += 1;
                    self.backquote(w, true)?;
                }
                _ => {
                    let s = self.pos;
                    while self
                        .byte()
                        .is_some_and(|c| !matches!(c, b'"' | b'\\' | b'$' | b'`'))
                    {
                        if self.b[self.pos] == b'\n' {
                            self.line += 1;
                        }
                        self.pos += 1;
                    }
                    w.push_str(&self.s[s..self.pos], true);
                }
            }
        }
    }

    /// After a `$`.
    fn dollar(&mut self, w: &mut Word, quoted: bool) -> Result<(), Error> {
        let Some(c) = self.byte() else {
            w.push_char('$', quoted);
            return Ok(());
        };
        let special = match c {
            b'?' => Some(Part::Status),
            b'#' => Some(Part::ArgCount),
            b'@' => Some(Part::Args { quoted }),
            b'*' => Some(Part::ArgsJoined { quoted }),
            b'$' => Some(Part::Pid),
            b'!' => Some(Part::LastJob),
            // One digit: `$10` is `$1` then `0`.
            b'0'..=b'9' => Some(Part::Arg {
                n: (c - b'0') as usize,
                quoted,
            }),
            _ => None,
        };
        if let Some(p) = special {
            self.pos += 1;
            w.parts.push(p);
            return Ok(());
        }
        match c {
            b'\'' if !quoted => {
                self.pos += 1;
                self.ansi_c(w)?;
            }
            b'(' if self.byte_at(1) == Some(b'(') => {
                self.pos += 2;
                self.enter()?;
                let e = self.arith_top()?;
                self.leave();
                w.parts.push(Part::Arith {
                    expr: Rc::new(e),
                    quoted,
                });
            }
            b'(' => {
                self.pos += 1;
                self.enter()?;
                let body = self.list()?;
                let t = self.next()?;
                if !matches!(t.kind, K::Op(Op::RParen)) {
                    return Err(self.expected_tok("')'", &t));
                }
                self.leave();
                w.parts.push(Part::Subst {
                    body: Rc::new(body),
                    quoted,
                });
            }
            b'{' => {
                self.pos += 1;
                self.enter()?;
                self.param(w, quoted)?;
                self.leave();
            }
            c if is_name_start(c as char) => {
                let start = self.pos;
                while self.byte().is_some_and(|c| is_name(c as char)) {
                    self.pos += 1;
                }
                w.parts.push(Part::Var {
                    name: String::from(&self.s[start..self.pos]),
                    quoted,
                });
            }
            _ => w.push_char('$', quoted),
        }
        Ok(())
    }

    /// After `${`.
    fn param(&mut self, w: &mut Word, quoted: bool) -> Result<(), Error> {
        fn bad(p: &mut P) -> Error {
            if p.pos >= p.b.len() {
                p.incomplete = true;
            }
            Error::BadSubstitution
        }
        // `${@}`, `${#}`...
        let special = match (self.byte(), self.byte_at(1)) {
            (Some(b'@'), Some(b'}')) => Some(Part::Args { quoted }),
            (Some(b'*'), Some(b'}')) => Some(Part::ArgsJoined { quoted }),
            (Some(b'#'), Some(b'}')) => Some(Part::ArgCount),
            (Some(b'?'), Some(b'}')) => Some(Part::Status),
            (Some(b'$'), Some(b'}')) => Some(Part::Pid),
            (Some(b'!'), Some(b'}')) => Some(Part::LastJob),
            (Some(b'!'), _) => return Err(Error::Unsupported(NO_INDIRECT)),
            _ => None,
        };
        if let Some(part) = special {
            self.pos += 2;
            w.parts.push(part);
            return Ok(());
        }
        // `${#NAME}`, `${#@}`.
        let length = self.byte() == Some(b'#')
            && self
                .byte_at(1)
                .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'@' | b'*'));
        if length {
            self.pos += 1;
        }
        if let Some(c @ (b'@' | b'*')) = self.byte() {
            self.pos += 1;
            if length {
                if self.byte() != Some(b'}') {
                    return Err(bad(self));
                }
                self.pos += 1;
                w.parts.push(Part::ArgCount);
                return Ok(());
            }
            return self.param_op(w, quoted, ParamName::All(c == b'*'), bad);
        }
        let start = self.pos;
        while self
            .byte()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'_')
            && self.pos - start < 256
        {
            self.pos += 1;
        }
        let name = &self.s[start..self.pos];
        if self.byte() == Some(b'[') {
            return Err(Error::Unsupported(NO_ARRAYS));
        }
        let name = if !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit()) {
            // Past any real count: unset.
            ParamName::Arg(name.parse().unwrap_or(usize::MAX))
        } else if valid_name(name) {
            ParamName::Var(String::from(name))
        } else {
            return Err(bad(self));
        };
        if self.byte() == Some(b'}') {
            self.pos += 1;
            let part = match (length, name) {
                (true, name) => Part::Param(Box::new(Param {
                    name,
                    op: ParamOp::Length,
                    word: Word::default(),
                    rep: Word::default(),
                    slice: None,
                    null: false,
                    quoted,
                })),
                (false, ParamName::Var(name)) => Part::Var { name, quoted },
                (false, ParamName::Arg(n)) => Part::Arg { n, quoted },
                (false, ParamName::All(_)) => return Err(bad(self)),
            };
            w.parts.push(part);
            return Ok(());
        }
        if length {
            return Err(bad(self));
        }
        self.param_op(w, quoted, name, bad)
    }

    /// `${NAME` taken: the operator, its word(s) and the `}`.
    fn param_op(
        &mut self,
        w: &mut Word,
        quoted: bool,
        name: ParamName,
        bad: fn(&mut Self) -> Error,
    ) -> Result<(), Error> {
        let (op, n, null) = match (self.byte(), self.byte_at(1)) {
            (Some(b':'), Some(b'-')) => (ParamOp::Default, 2, true),
            (Some(b':'), Some(b'=')) => (ParamOp::Assign, 2, true),
            (Some(b':'), Some(b'+')) => (ParamOp::Alternate, 2, true),
            (Some(b':'), Some(b'?')) => (ParamOp::Error, 2, true),
            (Some(b'-'), _) => (ParamOp::Default, 1, false),
            (Some(b'='), _) => (ParamOp::Assign, 1, false),
            (Some(b'+'), _) => (ParamOp::Alternate, 1, false),
            (Some(b'?'), _) => (ParamOp::Error, 1, false),
            (Some(b'#'), Some(b'#')) => (ParamOp::Prefix { longest: true }, 2, false),
            (Some(b'%'), Some(b'%')) => (ParamOp::Suffix { longest: true }, 2, false),
            (Some(b'#'), _) => (ParamOp::Prefix { longest: false }, 1, false),
            (Some(b'%'), _) => (ParamOp::Suffix { longest: false }, 1, false),
            (Some(b'/'), c) => {
                let anchor = match c {
                    Some(b'#') => Anchor::Start,
                    Some(b'%') => Anchor::End,
                    _ => Anchor::Any,
                };
                let all = c == Some(b'/');
                let n = if all || anchor != Anchor::Any { 2 } else { 1 };
                (ParamOp::Replace { all, anchor }, n, false)
            }
            (Some(b'^'), c) => {
                let all = c == Some(b'^');
                (ParamOp::Case { upper: true, all }, 1 + all as usize, false)
            }
            (Some(b','), c) => {
                let all = c == Some(b',');
                (ParamOp::Case { upper: false, all }, 1 + all as usize, false)
            }
            (Some(b':'), _) => (ParamOp::Slice, 1, false),
            _ => return Err(bad(self)),
        };
        self.pos += n;
        let mut param = Param {
            name,
            op,
            word: Word::default(),
            rep: Word::default(),
            slice: None,
            null,
            quoted,
        };
        match op {
            ParamOp::Case { .. } => {
                if self.byte() != Some(b'}') {
                    return Err(bad(self));
                }
                self.pos += 1;
            }
            ParamOp::Slice => {
                let off = self.arith_to(b':')?;
                let len = if self.byte() == Some(b':') {
                    self.pos += 1;
                    Some(self.arith_to(b'}')?)
                } else {
                    None
                };
                if self.byte() != Some(b'}') {
                    return Err(bad(self));
                }
                self.pos += 1;
                param.slice = Some(Box::new((off, len)));
            }
            ParamOp::Replace { .. } => {
                let (pat, end) = self.brace_word_to(false, true)?;
                param.word = pat;
                if end == b'/' {
                    param.rep = self.brace_word(quoted)?;
                }
            }
            ParamOp::Prefix { .. } | ParamOp::Suffix { .. } => {
                param.word = self.brace_word(false)?;
            }
            _ => {
                param.word = self.brace_word(quoted)?;
                // `${u:-~/x}`: the word starts with a tilde as a word would (not quoted).
                if !quoted {
                    tilde(&mut param.word, false);
                }
            }
        }
        w.parts.push(Part::Param(Box::new(param)));
        Ok(())
    }

    /// An arithmetic expression inside `${...}`, up to `stop` or `}` (not taken).
    fn arith_to(&mut self, stop: u8) -> Result<Arith, Error> {
        let e = self.a_comma()?;
        match self.apeek.take() {
            None | Some(A::Bad)
                if matches!(self.byte(), Some(b'}')) || self.byte() == Some(stop) =>
            {
                Ok(e)
            }
            Some(A::Op(":")) if stop == b':' => {
                // a_lex took the `:`: give it back.
                self.pos -= 1;
                Ok(e)
            }
            _ if self.pos >= self.b.len() => Err(self.eof(Error::BadSubstitution)),
            _ => Err(Error::BadSubstitution),
        }
    }

    /// After `$'`: an ANSI-C string (`\n`, `\t`, `\r`, `\\`, `\'`, `\"`, `\a`, `\b`, `\e`, `\f`,
    /// `\v`, `\0NNN`/`\NNN` octal, `\xHH`), quoted.
    fn ansi_c(&mut self, w: &mut Word) -> Result<(), Error> {
        w.mark_quoted();
        let mut text = String::new();
        loop {
            let Some(c) = self.byte() else {
                return Err(self.eof(Error::UnterminatedQuote));
            };
            match c {
                b'\'' => {
                    self.pos += 1;
                    break;
                }
                b'\\' => {
                    self.pos += 1;
                    let Some(e) = self.byte() else {
                        return Err(self.eof(Error::UnterminatedQuote));
                    };
                    self.pos += 1;
                    let ch = match e {
                        b'n' => '\n',
                        b't' => '\t',
                        b'r' => '\r',
                        b'a' => '\x07',
                        b'b' => '\x08',
                        b'e' | b'E' => '\x1b',
                        b'f' => '\x0c',
                        b'v' => '\x0b',
                        b'\\' | b'\'' | b'"' | b'?' => e as char,
                        b'x' => {
                            let mut v = 0u32;
                            let mut n = 0;
                            while n < 2
                                && let Some(d) = self.byte().and_then(|b| (b as char).to_digit(16))
                            {
                                v = v * 16 + d;
                                self.pos += 1;
                                n += 1;
                            }
                            if n == 0 {
                                text.push_str("\\x");
                                continue;
                            }
                            char::from_u32(v).unwrap_or('?')
                        }
                        b'0'..=b'7' => {
                            let mut v = (e - b'0') as u32;
                            let mut n = 1;
                            while n < 3
                                && let Some(d @ b'0'..=b'7') = self.byte()
                            {
                                v = v * 8 + (d - b'0') as u32;
                                self.pos += 1;
                                n += 1;
                            }
                            char::from_u32(v & 0xff).unwrap_or('?')
                        }
                        b'\n' => {
                            self.line += 1;
                            text.push('\\');
                            '\n'
                        }
                        _ => {
                            self.pos -= 1;
                            let ch = self.char();
                            text.push('\\');
                            ch
                        }
                    };
                    text.push(ch);
                }
                _ => {
                    if c == b'\n' {
                        self.line += 1;
                    }
                    text.push(self.char());
                }
            }
        }
        // A NUL ends the string (a shell string holds none; bash does the same).
        if let Some(i) = text.find('\0') {
            text.truncate(i);
        }
        w.push_str(&text, true);
        Ok(())
    }

    /// The word of `${NAME op word}`, up to the `}` (taken). Blanks and operators are
    /// ordinary characters in it; `quoted`: it is inside double quotes.
    fn brace_word(&mut self, quoted: bool) -> Result<Word, Error> {
        self.brace_word_to(quoted, false).map(|(w, _)| w)
    }

    /// [`Self::brace_word`], also ended by a `/` when `slash`: the word and what ended it.
    fn brace_word_to(&mut self, quoted: bool, slash: bool) -> Result<(Word, u8), Error> {
        let mut w = Word::default();
        loop {
            let Some(c) = self.byte() else {
                return Err(self.eof(Error::BadSubstitution));
            };
            match c {
                b'}' => {
                    self.pos += 1;
                    return Ok((w, c));
                }
                b'/' if slash => {
                    self.pos += 1;
                    return Ok((w, c));
                }
                b'\'' if !quoted => {
                    self.pos += 1;
                    w.mark_quoted();
                    let start = self.pos;
                    let Some(k) = self.b[start..].iter().position(|&b| b == b'\'') else {
                        self.pos = self.b.len();
                        return Err(self.eof(Error::UnterminatedQuote));
                    };
                    let text = &self.s[start..start + k];
                    self.line += text.bytes().filter(|&b| b == b'\n').count() as u32;
                    w.push_str(text, true);
                    self.pos = start + k + 1;
                }
                b'"' => {
                    self.pos += 1;
                    self.dquote(&mut w)?;
                }
                b'\\' => {
                    self.pos += 1;
                    match self.byte() {
                        None => return Err(self.eof(Error::BadSubstitution)),
                        Some(b'\n') => {
                            self.pos += 1;
                            self.line += 1;
                        }
                        Some(c) if !quoted || matches!(c, b'$' | b'`' | b'"' | b'\\' | b'}') => {
                            let ch = self.char();
                            w.push_char(ch, true);
                        }
                        Some(_) => w.push_char('\\', true),
                    }
                }
                // `$'...'` is ANSI-C quoting here even inside double quotes (bash's extquote:
                // `"${x//$'\t'/ }"`).
                b'$' if quoted && self.byte_at(1) == Some(b'\'') => {
                    self.pos += 2;
                    self.ansi_c(&mut w)?;
                }
                b'$' => {
                    self.pos += 1;
                    self.dollar(&mut w, quoted)?;
                }
                b'`' => {
                    self.pos += 1;
                    self.backquote(&mut w, quoted)?;
                }
                _ => {
                    let ch = self.char();
                    w.push_char(ch, quoted);
                }
            }
        }
    }

    /// After a `` ` ``: the text up to the closing one (`\` escapes `$`, `` ` ``, `\`, and
    /// `"` inside double quotes), parsed as a list.
    fn backquote(&mut self, w: &mut Word, quoted: bool) -> Result<(), Error> {
        let line = self.line;
        let mut text = String::new();
        loop {
            let Some(c) = self.byte() else {
                return Err(self.eof(Error::UnterminatedQuote));
            };
            match c {
                b'`' => {
                    self.pos += 1;
                    break;
                }
                b'\\' => match self.byte_at(1) {
                    Some(b'$' | b'`' | b'\\') => {
                        text.push(self.b[self.pos + 1] as char);
                        self.pos += 2;
                    }
                    Some(b'"') if quoted => {
                        text.push('"');
                        self.pos += 2;
                    }
                    _ => {
                        text.push('\\');
                        self.pos += 1;
                    }
                },
                _ => text.push(self.char()),
            }
        }
        self.enter()?;
        let mut sub = P::new(&text, line, self.depth);
        sub.brace_budget = self.brace_budget;
        let body = sub.program()?;
        self.brace_budget = sub.brace_budget;
        self.leave();
        w.parts.push(Part::Subst {
            body: Rc::new(body),
            quoted,
        });
        Ok(())
    }

    /// Reads the bodies of the here-documents started on the line that just ended.
    fn read_heres(&mut self) -> Result<(), Error> {
        if self.here.is_empty() {
            return Ok(());
        }
        self.edits.keep = true;
        for h in core::mem::take(&mut self.here) {
            let first = self.line;
            let mut body = String::new();
            loop {
                if self.pos >= self.b.len() {
                    return Err(self.eof(Error::HereDoc));
                }
                let end = self.b[self.pos..]
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(self.b.len(), |k| self.pos + k);
                let mut l = &self.s[self.pos..end];
                self.pos = (end + 1).min(self.b.len());
                if end < self.b.len() {
                    self.line += 1;
                }
                if h.strip {
                    l = l.trim_start_matches('\t');
                }
                if l == h.delim {
                    break;
                }
                body.push_str(l);
                body.push('\n');
            }
            let word = if h.quoted {
                Word::quoted(body)
            } else {
                self.enter()?;
                let mut sub = P::new(&body, first, self.depth);
                let w = sub.here_body()?;
                self.leave();
                w
            };
            let _ = h.slot.set(word);
        }
        Ok(())
    }

    /// The whole text as an unquoted here-document's body.
    fn here_body(&mut self) -> Result<Word, Error> {
        let mut w = Word::default();
        w.mark_quoted();
        while let Some(c) = self.byte() {
            match c {
                b'\\' => match self.byte_at(1) {
                    Some(b'$' | b'`' | b'\\') => {
                        w.push_char(self.b[self.pos + 1] as char, true);
                        self.pos += 2;
                    }
                    Some(b'\n') => {
                        self.pos += 2;
                        self.line += 1;
                    }
                    _ => {
                        w.push_char('\\', true);
                        self.pos += 1;
                    }
                },
                b'$' => {
                    self.pos += 1;
                    self.dollar(&mut w, true)?;
                }
                b'`' => {
                    self.pos += 1;
                    self.backquote(&mut w, true)?;
                }
                _ => {
                    let s = self.pos;
                    while self
                        .byte()
                        .is_some_and(|c| !matches!(c, b'\\' | b'$' | b'`'))
                    {
                        if self.b[self.pos] == b'\n' {
                            self.line += 1;
                        }
                        self.pos += 1;
                    }
                    w.push_str(&self.s[s..self.pos], true);
                }
            }
        }
        Ok(w)
    }

    // ---- tokens --------------------------------------------------------------------------

    fn peek(&mut self) -> Result<&Tok, Error> {
        if self.peeked.is_none() {
            let t = self.lex()?;
            self.peeked = Some(t);
        }
        Ok(self.peeked.as_ref().expect("just set"))
    }

    fn next(&mut self) -> Result<Tok, Error> {
        let t = match self.peeked.take() {
            Some(t) => t,
            None => self.lex()?,
        };
        self.last_end = t.end;
        Ok(t)
    }

    fn expected_tok(&mut self, want: &'static str, t: &Tok) -> Error {
        if matches!(t.kind, K::Eof) {
            self.incomplete = true;
        }
        Error::Expected(want, t.describe())
    }

    /// `want` was expected where the next token is.
    fn expected(&mut self, want: &'static str) -> Error {
        match self.peek() {
            Ok(_) => {
                let t = self.peeked.take().expect("peeked");
                let e = self.expected_tok(want, &t);
                self.peeked = Some(t);
                e
            }
            Err(e) => e,
        }
    }

    /// Skips newlines.
    fn linebreak(&mut self) -> Result<(), Error> {
        while matches!(self.peek()?.kind, K::Newline) {
            self.next()?;
        }
        Ok(())
    }

    /// The next token can start a command.
    fn starts_command(&mut self) -> Result<bool, Error> {
        let t = self.peek()?;
        Ok(match &t.kind {
            K::Word(w) => !w.plain().is_some_and(closing),
            K::Op(op) => op.is_redir() || *op == Op::LParen,
            _ => false,
        })
    }

    fn missing(&mut self, op: &'static str) -> Error {
        if matches!(self.peek().map(|t| &t.kind), Ok(K::Eof)) {
            self.incomplete = true;
        }
        Error::Missing(op)
    }

    /// The next token is the reserved word `kw` (taken).
    fn keyword(&mut self, kw: &str) -> Result<bool, Error> {
        if self.peek()?.keyword() == Some(kw) {
            self.next()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn expect_keyword(&mut self, kw: &str, desc: &'static str) -> Result<(), Error> {
        if self.keyword(kw)? {
            Ok(())
        } else {
            Err(self.expected(desc))
        }
    }

    // ---- grammar -------------------------------------------------------------------------

    fn program(&mut self) -> Result<List, Error> {
        let l = self.list()?;
        let t = self.next()?;
        match t.kind {
            K::Eof => Ok(l),
            K::Op(Op::DSemi) => Err(Error::Missing(";")),
            _ => Err(Error::Unexpected(t.describe())),
        }
    }

    /// A list, up to what cannot continue it (left for the caller: the end, `)`, `;;`, a
    /// closing reserved word).
    fn list(&mut self) -> Result<List, Error> {
        let mut list = Vec::new();
        loop {
            self.linebreak()?;
            match &self.peek()?.kind {
                K::Eof | K::Op(Op::RParen | Op::DSemi) => break,
                K::Word(w) if w.plain().is_some_and(closing) => break,
                K::Op(op @ (Op::Semi | Op::Amp | Op::Pipe | Op::PipeBoth | Op::And | Op::Or)) => {
                    return Err(Error::Missing(op.text()));
                }
                _ => {}
            }
            let mut a = self.and_or()?;
            let t = self.peek()?;
            match &t.kind {
                K::Op(Op::Semi) => {
                    self.next()?;
                }
                K::Op(Op::Amp) => {
                    a.background = true;
                    self.next()?;
                }
                K::Newline => {
                    let at = t.start;
                    self.mark_separator(at);
                    self.next()?;
                }
                K::Eof | K::Op(Op::RParen | Op::DSemi) => {}
                K::Word(w) if w.plain().is_some_and(closing) => {}
                K::Op(op) => return Err(Error::Missing(op.text())),
                K::Word(_) => return Err(Error::Expected("';' or newline", "a word")),
            }
            list.push(a);
        }
        Ok(list)
    }

    /// The newline at `at` separates commands (`; ` in a one-line history entry).
    fn mark_separator(&mut self, at: usize) {
        if let Some(e) = self.edits.edits.iter_mut().rev().find(|e| e.0 == at) {
            e.2 = "; ";
        }
    }

    fn and_or(&mut self) -> Result<AndOr, Error> {
        let first = self.pipeline()?;
        let mut a = AndOr {
            first,
            rest: Vec::new(),
            background: false,
        };
        loop {
            let c = match self.peek()?.kind {
                K::Op(Op::And) => Connector::And,
                K::Op(Op::Or) => Connector::Or,
                _ => break,
            };
            self.next()?;
            // A newline may follow `&&` / `||`.
            self.linebreak()?;
            let op = if c == Connector::And { "&&" } else { "||" };
            if !self.starts_command()? {
                return Err(self.missing(op));
            }
            a.rest.push((c, self.pipeline()?));
        }
        Ok(a)
    }

    fn pipeline(&mut self) -> Result<Pipeline, Error> {
        let mut p = Pipeline::default();
        if self.keyword("time")? {
            p.time = true;
            if !self.starts_command()? {
                return Err(self.expected("a command after 'time'"));
            }
        }
        if self.keyword("!")? {
            p.bang = true;
            // `! ! cmd`: each `!` negates again.
            while self.keyword("!")? {
                p.bang = !p.bang;
            }
            if !self.starts_command()? {
                return Err(self.expected("a command after '!'"));
            }
        }
        loop {
            if !self.starts_command()? {
                return Err(self.missing("|"));
            }
            p.commands.push(self.command()?);
            if p.commands.len() > PIPELINE_MAX {
                return Err(Error::PipelineTooLong);
            }
            if let K::Op(op @ (Op::Pipe | Op::PipeBoth)) = self.peek()?.kind {
                if op == Op::PipeBoth
                    && let Some(c) = p.commands.last_mut()
                {
                    c.redirs.push(Redir {
                        kind: RedirKind::ErrToOut,
                        target: Word::default(),
                        here: None,
                    });
                }
                self.next()?;
                self.linebreak()?;
            } else {
                return Ok(p);
            }
        }
    }

    fn command(&mut self) -> Result<Command, Error> {
        let t = self.peek()?;
        let (line, start) = (t.line, t.start);
        if matches!(t.kind, K::Op(Op::LParen)) {
            // `((`: arithmetic (the peeked `(` ends right before the second).
            if t.end == self.pos && self.byte() == Some(b'(') {
                return self.compound(line, start);
            }
            return Err(Error::Subshell);
        }
        if let K::Word(w) = &t.kind
            && w.plain() == Some("[[")
        {
            return self.compound(line, start);
        }
        match t.keyword() {
            Some("{" | "if" | "while" | "until" | "for" | "case") => self.compound(line, start),
            _ => self.simple(line, start),
        }
    }

    /// After `((`: the expression and `))`.
    fn arith_command(&mut self) -> Result<Kind, Error> {
        self.pos += 1;
        self.peeked = None;
        let e = self.arith_top()?;
        Ok(Kind::Arith(e))
    }

    /// After `for ((`: `init; cond; step))`, then the body.
    fn arith_for(&mut self) -> Result<Kind, Error> {
        self.pos += 1;
        self.peeked = None;
        let mut parts: [Option<Arith>; 3] = [None, None, None];
        for (i, part) in parts.iter_mut().enumerate() {
            let last = i == 2;
            if !matches!(self.a_peek()?, A::Bad | A::Op(")")) {
                *part = Some(self.a_comma()?);
            }
            match self.a_next()? {
                A::Bad if !last && self.byte() == Some(b';') => self.pos += 1,
                A::Op(")") if last && self.byte() == Some(b')') => self.pos += 1,
                _ if self.incomplete => return Err(Error::Arith("missing '))'")),
                _ if last => return Err(Error::Arith("expected '))'")),
                _ => return Err(Error::Arith("expected ';'")),
            }
        }
        let [init, cond, step] = parts;
        if matches!(self.peek()?.kind, K::Op(Op::Semi)) {
            self.next()?;
        }
        self.linebreak()?;
        let body = if self.keyword("{")? {
            let l = self.body()?;
            self.expect_keyword("}", "'}'")?;
            l
        } else {
            self.expect_keyword("do", "'do'")?;
            let l = self.body()?;
            self.expect_keyword("done", "'done'")?;
            l
        };
        Ok(Kind::ArithFor {
            init,
            cond,
            step,
            body,
        })
    }

    /// After `[[`: the words up to `]]`. `&&`, `||`, `(`, `)`, `<`, `>` are operators there;
    /// newlines are blanks.
    fn double_test(&mut self) -> Result<Kind, Error> {
        let mut words = Vec::new();
        loop {
            let t = self.next()?;
            let op = match t.kind {
                K::Word(w) => match w.plain() {
                    Some("]]") => break,
                    Some("=~") => return Err(Error::Unsupported(NO_REGEX)),
                    _ => {
                        let mut w = w;
                        tilde(&mut w, false);
                        words.push(w);
                        continue;
                    }
                },
                K::Newline => continue,
                K::Op(o @ (Op::And | Op::Or | Op::LParen | Op::RParen | Op::In | Op::Out)) => o,
                _ => return Err(self.expected_tok("']]'", &t)),
            };
            let text = match op {
                Op::In => "<",
                Op::Out => ">",
                o => o.text(),
            };
            words.push(Word {
                parts: alloc::vec![Part::Lit {
                    text: String::from(text),
                    quoted: false,
                }],
            });
        }
        if words.is_empty() {
            return Err(self.expected("an expression after '[['"));
        }
        Ok(Kind::Test(words))
    }

    fn compound(&mut self, line: u32, start: usize) -> Result<Command, Error> {
        self.enter()?;
        let kw = self.next()?;
        let word = match &kw.kind {
            K::Op(Op::LParen) => "((",
            K::Word(w) if w.plain() == Some("[[") => "[[",
            _ => kw.keyword().unwrap_or(""),
        };
        let kind = match word {
            "((" => self.arith_command()?,
            "[[" => self.double_test()?,
            "{" => {
                let l = self.body()?;
                self.expect_keyword("}", "'}'")?;
                Kind::Group(l)
            }
            "if" => {
                let mut arms = Vec::new();
                let mut otherwise = None;
                loop {
                    let cond = self.body()?;
                    self.expect_keyword("then", "'then'")?;
                    let body = self.body()?;
                    arms.push((cond, body));
                    if self.keyword("elif")? {
                        continue;
                    }
                    if self.keyword("else")? {
                        otherwise = Some(self.body()?);
                    }
                    self.expect_keyword("fi", "'fi'")?;
                    break;
                }
                Kind::If { arms, otherwise }
            }
            w @ ("while" | "until") => {
                let until = w == "until";
                let cond = self.body()?;
                self.expect_keyword("do", "'do'")?;
                let body = self.body()?;
                self.expect_keyword("done", "'done'")?;
                Kind::Loop { cond, body, until }
            }
            "for" => self.for_clause()?,
            _ => self.case_clause()?,
        };
        self.leave();
        let mut c = Command {
            line,
            ..Command::default()
        };
        while matches!(self.peek()?.kind, K::Op(op) if op.is_redir()) {
            self.redir(&mut c.redirs)?;
        }
        c.compound = Some(Box::new(Compound {
            kind,
            src: self.source(start),
        }));
        Ok(c)
    }

    fn source(&self, start: usize) -> Source {
        Source {
            text: self.rc.clone(),
            start: start as u32,
            end: self.last_end.max(start) as u32,
        }
    }

    /// A list that must hold at least one command.
    fn body(&mut self) -> Result<List, Error> {
        let l = self.list()?;
        if l.is_empty() {
            return Err(self.expected("a command"));
        }
        Ok(l)
    }

    fn for_clause(&mut self) -> Result<Kind, Error> {
        let t = self.next()?;
        if matches!(t.kind, K::Op(Op::LParen)) && t.end == self.pos && self.byte() == Some(b'(') {
            return self.arith_for();
        }
        let name = match &t.kind {
            K::Word(w) if w.plain().is_some_and(valid_name) => {
                String::from(w.plain().unwrap_or(""))
            }
            _ => return Err(self.expected_tok("a variable name after 'for'", &t)),
        };
        let mut words = None;
        // `for x; do`, `for x do`, `for x\nin ...`.
        if matches!(self.peek()?.kind, K::Op(Op::Semi)) {
            self.next()?;
        } else {
            self.linebreak()?;
            if self.keyword("in")? {
                let mut ws = Vec::new();
                loop {
                    let t = self.next()?;
                    match t.kind {
                        K::Word(w) => self.push_word(&mut ws, w)?,
                        K::Op(Op::Semi) => break,
                        K::Newline => {
                            self.mark_separator(t.start);
                            break;
                        }
                        _ => return Err(self.expected_tok("';' or newline", &t)),
                    }
                }
                words = Some(ws);
            }
        }
        self.linebreak()?;
        self.expect_keyword("do", "'do'")?;
        let body = self.body()?;
        self.expect_keyword("done", "'done'")?;
        Ok(Kind::For { name, words, body })
    }

    fn case_clause(&mut self) -> Result<Kind, Error> {
        let t = self.next()?;
        let K::Word(mut word) = t.kind else {
            return Err(self.expected_tok("a word after 'case'", &t));
        };
        tilde(&mut word, false);
        self.linebreak()?;
        self.expect_keyword("in", "'in'")?;
        let mut arms = Vec::new();
        loop {
            self.linebreak()?;
            if self.keyword("esac")? {
                break;
            }
            if matches!(self.peek()?.kind, K::Op(Op::LParen)) {
                self.next()?;
            }
            let mut patterns = Vec::new();
            loop {
                let t = self.next()?;
                match t.kind {
                    K::Word(w) => patterns.push(w),
                    _ => return Err(self.expected_tok("a pattern", &t)),
                }
                let t = self.next()?;
                match t.kind {
                    K::Op(Op::Pipe) => {}
                    K::Op(Op::RParen) => break,
                    _ => return Err(self.expected_tok("')'", &t)),
                }
            }
            let body = self.list()?;
            arms.push(CaseArm { patterns, body });
            match &self.peek()?.kind {
                K::Op(Op::DSemi) => {
                    self.next()?;
                }
                K::Word(w) if w.plain() == Some("esac") => {}
                _ => return Err(self.expected("';;' or 'esac'")),
            }
        }
        Ok(Kind::Case { word, arms })
    }

    fn simple(&mut self, line: u32, start: usize) -> Result<Command, Error> {
        let mut c = Command {
            line,
            ..Command::default()
        };
        loop {
            match &self.peek()?.kind {
                K::Word(_) => {
                    let K::Word(w) = self.next()?.kind else {
                        unreachable!("peeked a word")
                    };
                    if c.words.is_empty() {
                        match assignment(w) {
                            Ok(mut a) => {
                                tilde(&mut a.1, true);
                                c.assigns.push(a);
                                continue;
                            }
                            Err(w) => {
                                if c.assigns.is_empty() && c.redirs.is_empty() {
                                    if matches!(self.peek()?.kind, K::Op(Op::LParen)) {
                                        return self.function(w, line, start);
                                    }
                                    if w.plain() == Some("function")
                                        && matches!(self.peek()?.kind, K::Word(_))
                                    {
                                        let K::Word(name) = self.next()?.kind else {
                                            unreachable!("peeked a word")
                                        };
                                        if matches!(self.peek()?.kind, K::Op(Op::LParen)) {
                                            return self.function(name, line, start);
                                        }
                                        return self.function_body(name, line, start);
                                    }
                                }
                                self.push_word(&mut c.words, w)?;
                            }
                        }
                    } else {
                        self.push_word(&mut c.words, w)?;
                    }
                }
                K::Op(op) if op.is_redir() => self.redir(&mut c.redirs)?,
                K::Op(Op::LParen) => {
                    if c.words.is_empty() && c.assigns.last().is_some_and(|a| a.1.parts.is_empty())
                    {
                        return Err(Error::Unsupported(NO_ARRAYS));
                    }
                    return Err(Error::Unexpected("'('"));
                }
                _ => break,
            }
        }
        Ok(c)
    }

    /// A command's word: `~` and brace expansion done.
    fn push_word(&mut self, words: &mut Vec<Word>, mut w: Word) -> Result<(), Error> {
        arg_tilde(&mut w);
        braces(w, words, &mut self.brace_budget)
    }

    /// `name ( ) compound`, after the name.
    fn function(&mut self, name: Word, line: u32, start: usize) -> Result<Command, Error> {
        self.next()?;
        let t = self.next()?;
        if !matches!(t.kind, K::Op(Op::RParen)) {
            return Err(self.expected_tok("')'", &t));
        }
        self.function_body(name, line, start)
    }

    /// A function's body, after `name()` or `function name`.
    fn function_body(&mut self, name: Word, line: u32, start: usize) -> Result<Command, Error> {
        let name = match name.plain() {
            Some(n) if valid_function_name(n) => String::from(n),
            _ => return Err(Error::Expected("a function name", "a word")),
        };
        self.linebreak()?;
        if !matches!(
            self.peek()?.keyword(),
            Some("{" | "if" | "while" | "until" | "for" | "case")
        ) {
            return Err(self.expected("'{' (a function body)"));
        }
        let t = self.peek()?;
        let (bl, bs) = (t.line, t.start);
        let body = self.compound(bl, bs)?;
        Ok(Command {
            line,
            compound: Some(Box::new(Compound {
                kind: Kind::Function(Rc::new(Function { name, body })),
                src: self.source(start),
            })),
            ..Command::default()
        })
    }

    fn redir(&mut self, redirs: &mut Vec<Redir>) -> Result<(), Error> {
        let K::Op(op) = self.next()?.kind else {
            unreachable!("peeked an operator")
        };
        if let Op::Redir(k @ (RedirKind::ErrToOut | RedirKind::OutToErr)) = op {
            redirs.push(Redir {
                kind: k,
                target: Word::default(),
                here: None,
            });
            return Ok(());
        }
        let t = self.next()?;
        let K::Word(mut target) = t.kind else {
            return Err(Error::NoTarget(op.text()));
        };
        tilde(&mut target, false);
        let kind = match op {
            Op::Out => RedirKind::Out,
            Op::Append => RedirKind::Append,
            Op::In => RedirKind::In,
            Op::HereString => RedirKind::HereString,
            Op::Redir(k) => k,
            Op::Here { strip } => {
                let raw = &self.s[t.start..t.end];
                let quoted = raw.contains(['\'', '"', '\\']);
                let mut delim = String::new();
                let mut it = raw.chars();
                while let Some(c) = it.next() {
                    match c {
                        '\'' | '"' => {}
                        '\\' => delim.extend(it.next()),
                        c => delim.push(c),
                    }
                }
                let slot = Rc::new(OnceCell::new());
                self.here.push(PendingHere {
                    delim,
                    strip,
                    quoted,
                    slot: slot.clone(),
                });
                redirs.push(Redir {
                    kind: RedirKind::Here,
                    target: Word::default(),
                    here: Some(slot),
                });
                return Ok(());
            }
            _ => unreachable!("a redirection operator"),
        };
        redirs.push(Redir {
            kind,
            target,
            here: None,
        });
        Ok(())
    }

    // ---- arithmetic ----------------------------------------------------------------------

    fn a_lex(&mut self) -> Result<A, Error> {
        while let Some(c) = self.byte() {
            match c {
                b' ' | b'\t' | b'\r' => self.pos += 1,
                b'\n' => {
                    self.pos += 1;
                    self.line += 1;
                }
                b'\\' if self.byte_at(1) == Some(b'\n') => {
                    self.pos += 2;
                    self.line += 1;
                }
                _ => break,
            }
        }
        let Some(c) = self.byte() else {
            self.incomplete = true;
            return Ok(A::Bad);
        };
        if c.is_ascii_digit() {
            let start = self.pos;
            while self.byte().is_some_and(|c| c.is_ascii_alphanumeric()) {
                self.pos += 1;
            }
            // `BASE#DIGITS`, `BASE#$n`.
            if self.byte() == Some(b'#') {
                let base: u32 = self.s[start..self.pos].parse().unwrap_or(0);
                if !(2..=64).contains(&base) {
                    return Err(Error::Arith("invalid base (2 to 64)"));
                }
                self.pos += 1;
                if self.byte() == Some(b'$') {
                    self.pos += 1;
                    let mut w = Word::default();
                    self.dollar(&mut w, true)?;
                    return Ok(A::Based(base, w));
                }
                while self
                    .byte()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == b'@' || c == b'_')
                {
                    self.pos += 1;
                }
            }
            return match crate::arith::parse_number(&self.s[start..self.pos]) {
                Some(n) => Ok(A::Num(n)),
                None => Err(Error::Arith("invalid number")),
            };
        }
        if is_name_start(c as char) {
            let start = self.pos;
            while self.byte().is_some_and(|c| is_name(c as char)) {
                self.pos += 1;
            }
            return Ok(A::Name(String::from(&self.s[start..self.pos])));
        }
        if c == b'$' {
            self.pos += 1;
            let mut w = Word::default();
            self.dollar(&mut w, true)?;
            return Ok(A::Word(w));
        }
        for op in ARITH_OPS {
            if self.b[self.pos..].starts_with(op.as_bytes()) {
                self.pos += op.len();
                return Ok(A::Op(op));
            }
        }
        Ok(A::Bad)
    }

    fn a_peek(&mut self) -> Result<&A, Error> {
        if self.apeek.is_none() {
            let t = self.a_lex()?;
            self.apeek = Some(t);
        }
        Ok(self.apeek.as_ref().expect("just set"))
    }

    fn a_next(&mut self) -> Result<A, Error> {
        match self.apeek.take() {
            Some(t) => Ok(t),
            None => self.a_lex(),
        }
    }

    fn a_op(&mut self, ops: &[&'static str]) -> Result<Option<&'static str>, Error> {
        if let A::Op(o) = self.a_peek()?
            && ops.contains(o)
        {
            let o = *o;
            self.apeek = None;
            return Ok(Some(o));
        }
        Ok(None)
    }

    /// `$((` taken: the expression and `))`.
    fn arith_top(&mut self) -> Result<Arith, Error> {
        let e = if matches!(self.a_peek()?, A::Op(")")) {
            Arith::Num(0)
        } else {
            self.a_comma()?
        };
        match self.a_next()? {
            A::Op(")") if self.byte() == Some(b')') => {
                self.pos += 1;
                Ok(e)
            }
            A::Op(")") if self.byte().is_none() => Err(self.eof(Error::Arith("missing '))'"))),
            _ if self.incomplete => Err(Error::Arith("missing '))'")),
            A::Op(_) | A::Num(_) | A::Name(_) | A::Word(_) | A::Based(..) => {
                Err(Error::Arith("unexpected token"))
            }
            A::Bad => Err(Error::Arith("missing '))'")),
        }
    }

    fn a_comma(&mut self) -> Result<Arith, Error> {
        let e = self.a_assign()?;
        if self.a_op(&[","])?.is_none() {
            return Ok(e);
        }
        let mut es = alloc::vec![e];
        loop {
            es.push(self.a_assign()?);
            if self.a_op(&[","])?.is_none() {
                return Ok(Arith::Comma(es));
            }
        }
    }

    fn a_assign(&mut self) -> Result<Arith, Error> {
        let lhs = self.a_cond()?;
        let Arith::Var(name) = &lhs else {
            return Ok(lhs);
        };
        let ops = [
            "=", "+=", "-=", "*=", "/=", "%=", "<<=", ">>=", "&=", "|=", "^=",
        ];
        let Some(op) = self.a_op(&ops)? else {
            return Ok(lhs);
        };
        let name = name.clone();
        self.enter()?;
        let rhs = self.a_assign()?;
        self.leave();
        let bin = match op {
            "=" => None,
            o => Some(BinOp::parse(&o[..o.len() - 1]).ok_or(Error::Arith("bad operator"))?),
        };
        Ok(Arith::Assign(name, bin, Box::new(rhs)))
    }

    fn a_cond(&mut self) -> Result<Arith, Error> {
        let c = self.a_binary(0)?;
        if self.a_op(&["?"])?.is_none() {
            return Ok(c);
        }
        self.enter()?;
        let t = self.a_comma()?;
        if self.a_op(&[":"])?.is_none() {
            return Err(Error::Arith("'?' without ':'"));
        }
        let f = self.a_cond()?;
        self.leave();
        Ok(Arith::Cond(Box::new(c), Box::new(t), Box::new(f)))
    }

    /// Binary operators by precedence level (lowest first), left-associative: a run of one
    /// level's operators is one flat node (no depth for long chains).
    fn a_binary(&mut self, level: usize) -> Result<Arith, Error> {
        const LEVELS: &[&[&str]] = &[
            &["||"],
            &["&&"],
            &["|"],
            &["^"],
            &["&"],
            &["==", "!="],
            &["<", "<=", ">", ">="],
            &["<<", ">>"],
            &["+", "-"],
            &["*", "/", "%"],
        ];
        if level == LEVELS.len() {
            return self.a_power();
        }
        let first = self.a_binary(level + 1)?;
        let Some(mut op) = self.a_op(LEVELS[level])? else {
            return Ok(first);
        };
        if level < 2 {
            let mut es = alloc::vec![first];
            loop {
                es.push(self.a_binary(level + 1)?);
                if self.a_op(LEVELS[level])?.is_none() {
                    return Ok(if level == 0 {
                        Arith::Or(es)
                    } else {
                        Arith::And(es)
                    });
                }
            }
        }
        let mut rest = Vec::new();
        loop {
            let b = BinOp::parse(op).ok_or(Error::Arith("bad operator"))?;
            rest.push((b, self.a_binary(level + 1)?));
            match self.a_op(LEVELS[level])? {
                Some(o) => op = o,
                None => return Ok(Arith::Chain(Box::new(first), rest)),
            }
        }
    }

    /// `**` binds tighter than `*`, to the right; unary operators bind tighter still.
    fn a_power(&mut self) -> Result<Arith, Error> {
        let base = self.a_unary()?;
        if self.a_op(&["**"])?.is_none() {
            return Ok(base);
        }
        self.enter()?;
        let exp = self.a_power()?;
        self.leave();
        Ok(Arith::Pow(Box::new(base), Box::new(exp)))
    }

    fn a_unary(&mut self) -> Result<Arith, Error> {
        if let Some(op) = self.a_op(&["-", "+", "!", "~", "++", "--"])? {
            self.enter()?;
            let e = match op {
                "++" | "--" => match self.a_next()? {
                    A::Name(n) => Arith::Step {
                        name: n,
                        delta: if op == "++" { 1 } else { -1 },
                        post: false,
                    },
                    _ => return Err(Error::Arith("'++'/'--' need a variable name")),
                },
                o => {
                    let operand = self.a_unary()?;
                    let u = match o {
                        "-" => UnOp::Neg,
                        "+" => UnOp::Plus,
                        "!" => UnOp::Not,
                        _ => UnOp::BitNot,
                    };
                    Arith::Unary(u, Box::new(operand))
                }
            };
            self.leave();
            return Ok(e);
        }
        match self.a_next()? {
            A::Num(n) => Ok(Arith::Num(n)),
            A::Word(w) => Ok(Arith::Word(w)),
            A::Based(b, w) => Ok(Arith::Based(b, w)),
            A::Name(n) => {
                if let Some(op) = self.a_op(&["++", "--"])? {
                    return Ok(Arith::Step {
                        name: n,
                        delta: if op == "++" { 1 } else { -1 },
                        post: true,
                    });
                }
                Ok(Arith::Var(n))
            }
            A::Op("(") => {
                self.enter()?;
                let e = self.a_comma()?;
                self.leave();
                match self.a_next()? {
                    A::Op(")") => Ok(e),
                    _ => Err(Error::Arith("missing ')'")),
                }
            }
            _ if self.incomplete => Err(Error::Arith("missing '))'")),
            _ => Err(Error::Arith("expected a number, a name or '('")),
        }
    }
}

/// Splits `NAME=value` (or `NAME+=value`: then the name keeps its `+`, see
/// [`Command::assigns`]) off a word: the first part must be unquoted text with a valid name
/// before its first `=`. Gives the word back when it is not an assignment.
fn assignment(w: Word) -> Result<(String, Word), Word> {
    let Some(Part::Lit {
        text,
        quoted: false,
    }) = w.parts.first()
    else {
        return Err(w);
    };
    let Some((name, rest)) = text.split_once('=') else {
        return Err(w);
    };
    if !valid_name(name.strip_suffix('+').unwrap_or(name)) {
        return Err(w);
    }
    let name = String::from(name);
    let rest = String::from(rest);
    let mut value = Word::default();
    if !rest.is_empty() {
        value.parts.push(Part::Lit {
            text: rest,
            quoted: false,
        });
    }
    value.parts.extend(w.parts.into_iter().skip(1));
    Ok((name, value))
}

// ---- brace expansion and `~` ---------------------------------------------------------------

/// Most words one word's brace expansion makes.
pub const BRACE_MAX: usize = 1 << 16;

/// What brace expansion may make in one text (a script, a `-c` string, an interactive line):
/// each word costs its length plus [`BRACE_WORD_COST`] (what the word itself takes). The words
/// are made when the text is parsed and kept in its tree, so this bounds the memory a short text
/// can demand (2.7 KB of `{A,b}` repeated would otherwise ask for gigabytes).
pub const BRACE_BUDGET: usize = 8 << 20;
const BRACE_WORD_COST: usize = 32;

pub const BRACE_TOO_MANY: &str = "brace expansion makes more than 65536 words";
pub const BRACE_TOO_BIG: &str = "brace expansion makes more than 8 MiB of words in one script";
const BRACE_TOO_DEEP: &str = "brace expansion nested more than 64 levels deep";

/// One piece of a word for brace expansion: a character written unquoted, or a part that
/// is not (quoted text, an expansion), which braces never look into.
enum It {
    C(char),
    P(Part),
}

/// A run of a made word: `it[a..b]`, or (`a >= EXTRA`) `extra[a - EXTRA..b - EXTRA]` (the text
/// of sequences). Words are lists of runs, so making them costs 8 bytes per run, not a copy.
#[derive(Clone, Copy)]
struct Run {
    a: u32,
    b: u32,
}

const EXTRA: u32 = 1 << 31;

/// A word being made: its runs and its length (bytes, an expansion counted as its weight).
#[derive(Clone, Default)]
struct Made {
    runs: Vec<Run>,
    len: usize,
}

impl Made {
    fn push(&mut self, r: Run, len: usize) {
        if r.a == r.b {
            return;
        }
        self.len += len;
        if let Some(last) = self.runs.last_mut()
            && last.b == r.a
        {
            last.b = r.b;
            return;
        }
        self.runs.push(r);
    }
}

/// Brace expansion (bash's, done once at parse time, before every other expansion): `{a,b}`
/// (alternatives, nested, with what comes before and after: `x{a,b{1,2}}y`) and `{N..M}`,
/// `{N..M..STEP}`, `{a..e}` (sequences: numbers keep the width of a zero-padded end). Only
/// unquoted braces count; `{}`, `{x}` and a brace without its pair stay as they are. Pushes
/// the words `w` makes to `out`, taking their cost from `budget`.
fn braces(w: Word, out: &mut Vec<Word>, budget: &mut usize) -> Result<(), Error> {
    let lit = |c: char| {
        w.parts
            .iter()
            .any(|p| matches!(p, Part::Lit { text, quoted: false } if text.contains(c)))
    };
    if !lit('{') || !lit('}') {
        out.push(w);
        return Ok(());
    }
    let mut it = Vec::new();
    for p in w.parts {
        match p {
            Part::Lit {
                text,
                quoted: false,
            } => it.extend(text.chars().map(It::C)),
            p => it.push(It::P(p)),
        }
    }
    if it.len() >= EXTRA as usize {
        return Err(Error::Unsupported(BRACE_TOO_BIG));
    }
    // Weights (prefix sums): a character its UTF-8 length, a part its text's or 16.
    let mut at = Vec::with_capacity(it.len() + 1);
    at.push(0usize);
    for x in &it {
        let w = match x {
            It::C(c) => c.len_utf8(),
            It::P(Part::Lit { text, .. }) => text.len().max(1),
            It::P(_) => 16,
        };
        at.push(at.last().unwrap_or(&0) + w);
    }
    // Each `{`'s matching `}` and its commas, in one pass.
    let mut close = alloc::vec![u32::MAX; it.len()];
    let mut commas: Vec<(u32, u32)> = Vec::new();
    let mut stack = Vec::new();
    for (i, x) in it.iter().enumerate() {
        match x {
            It::C('{') => stack.push(i),
            It::C(',') => {
                if let Some(&o) = stack.last() {
                    commas.push((o as u32, i as u32));
                }
            }
            It::C('}') => {
                if let Some(o) = stack.pop() {
                    close[o] = i as u32;
                }
            }
            _ => {}
        }
    }
    let mut b = Braces {
        it: &it,
        at,
        close,
        commas,
        extra: String::new(),
        made: 0,
        budget: *budget,
    };
    let words = b.expand(0, it.len() as u32, 0)?;
    // What the words cost is checked as they are combined; this is the final account.
    *budget = b.charge(&words, *budget)?;
    out.reserve(words.len());
    for m in words {
        let mut w = Word::default();
        for r in m.runs {
            if r.a >= EXTRA {
                w.push_str(
                    &b.extra[(r.a - EXTRA) as usize..(r.b - EXTRA) as usize],
                    false,
                );
                continue;
            }
            for x in &it[r.a as usize..r.b as usize] {
                match x {
                    It::C(c) => w.push_char(*c, false),
                    It::P(p) => w.parts.push(p.clone()),
                }
            }
        }
        out.push(w);
    }
    Ok(())
}

struct Braces<'a> {
    it: &'a [It],
    /// `at[i]`: the weight of `it[..i]`.
    at: Vec<usize>,
    close: Vec<u32>,
    /// (the `{`, a comma directly inside it), in order.
    commas: Vec<(u32, u32)>,
    /// The text of the sequences' words.
    extra: String,
    /// Words made so far, intermediate ones included.
    made: usize,
    /// The script's budget when this word started.
    budget: usize,
}

impl Braces<'_> {
    fn run(&self, a: u32, b: u32) -> (Run, usize) {
        (Run { a, b }, self.at[b as usize] - self.at[a as usize])
    }

    /// What `words` cost, taken from `budget`: what is left, or the error.
    fn charge(&self, words: &[Made], budget: usize) -> Result<usize, Error> {
        let cost = words
            .iter()
            .fold(0usize, |s, m| s.saturating_add(m.len + BRACE_WORD_COST));
        budget
            .checked_sub(cost)
            .ok_or(Error::Unsupported(BRACE_TOO_BIG))
    }

    /// The words `it[a..b]` makes.
    fn expand(&mut self, a: u32, b: u32, depth: usize) -> Result<Vec<Made>, Error> {
        if depth > DEPTH_MAX {
            return Err(Error::Unsupported(BRACE_TOO_DEEP));
        }
        let mut res: Vec<Made> = alloc::vec![Made::default()];
        let mut i = a;
        // Start of the literal run not yet added to `res`.
        let mut from = a;
        while i < b {
            let end = self.close[i as usize];
            if matches!(self.it[i as usize], It::C('{'))
                && end < b
                && let Some(alts) = self.alternatives(i, end, depth)?
            {
                let (r, len) = self.run(from, i);
                for m in res.iter_mut() {
                    m.push(r, len);
                }
                let n = res.len().saturating_mul(alts.len());
                if n > BRACE_MAX {
                    return Err(Error::Unsupported(BRACE_TOO_MANY));
                }
                // The bytes the product holds, checked before it is made.
                let lens = |v: &[Made]| v.iter().fold(0usize, |s, m| s.saturating_add(m.len));
                let bytes = lens(&res)
                    .saturating_mul(alts.len())
                    .saturating_add(lens(&alts).saturating_mul(res.len()))
                    .saturating_add(n.saturating_mul(BRACE_WORD_COST));
                if bytes > self.budget {
                    return Err(Error::Unsupported(BRACE_TOO_BIG));
                }
                let mut next = Vec::with_capacity(n);
                for r in &res {
                    for alt in &alts {
                        let mut x = r.clone();
                        x.len += alt.len;
                        for run in &alt.runs {
                            x.push(*run, 0);
                        }
                        next.push(x);
                    }
                }
                self.made = self.made.saturating_add(n);
                if self.made > 4 * BRACE_MAX {
                    return Err(Error::Unsupported(BRACE_TOO_MANY));
                }
                res = next;
                i = end + 1;
                from = i;
                continue;
            }
            i += 1;
        }
        let (r, len) = self.run(from, b);
        for m in res.iter_mut() {
            m.push(r, len);
        }
        Ok(res)
    }

    /// What the braces at `o..=c` stand for: their alternatives (expanded) or their sequence;
    /// `None` when they are literal.
    fn alternatives(&mut self, o: u32, c: u32, depth: usize) -> Result<Option<Vec<Made>>, Error> {
        let first = self.commas.partition_point(|&(x, _)| x < o);
        let cs: Vec<u32> = self.commas[first..]
            .iter()
            .take_while(|&&(x, _)| x == o)
            .map(|&(_, k)| k)
            .collect();
        if cs.is_empty() {
            let mut text = String::new();
            for x in &self.it[o as usize + 1..c as usize] {
                match x {
                    It::C(ch) => text.push(*ch),
                    It::P(_) => return Ok(None),
                }
            }
            let Some(words) = sequence(&text, self.budget)? else {
                return Ok(None);
            };
            let mut out = Vec::with_capacity(words.len());
            for wd in words {
                let a = self.extra.len();
                self.extra.push_str(&wd);
                let b = self.extra.len();
                if b >= EXTRA as usize {
                    return Err(Error::Unsupported(BRACE_TOO_BIG));
                }
                let mut m = Made::default();
                m.push(
                    Run {
                        a: EXTRA + a as u32,
                        b: EXTRA + b as u32,
                    },
                    wd.len(),
                );
                out.push(m);
            }
            return Ok(Some(out));
        }
        let mut alts = Vec::new();
        let mut from = o + 1;
        for k in cs.into_iter().chain(core::iter::once(c)) {
            alts.extend(self.expand(from, k, depth + 1)?);
            if alts.len() > BRACE_MAX {
                return Err(Error::Unsupported(BRACE_TOO_MANY));
            }
            from = k + 1;
        }
        Ok(Some(alts))
    }
}

/// `N..M[..STEP]` or `a..e[..STEP]`: the words; `None` when it is not a sequence. Any `i64`
/// bounds and step work (the values are computed in `i128`); the words must fit in `budget`.
fn sequence(t: &str, budget: usize) -> Result<Option<Vec<String>>, Error> {
    let f: Vec<&str> = t.split("..").collect();
    if !(2..=3).contains(&f.len()) {
        return Ok(None);
    }
    let int = |x: &str| -> Option<i64> {
        let d = x.strip_prefix(['-', '+']).unwrap_or(x);
        if d.is_empty() || !d.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        x.parse().ok()
    };
    let step = match f.get(2) {
        Some(x) => match int(x) {
            Some(s) => s.unsigned_abs().max(1),
            None => return Ok(None),
        },
        None => 1,
    };
    let chr = |x: &str| {
        let mut c = x.chars();
        match (c.next(), c.next()) {
            (Some(a), None) if a.is_ascii_alphabetic() => Some(a as i64),
            _ => None,
        }
    };
    let (a, b, letters) = match (int(f[0]), int(f[1]), chr(f[0]), chr(f[1])) {
        (Some(a), Some(b), _, _) => (a, b, false),
        (_, _, Some(a), Some(b)) => (a, b, true),
        _ => return Ok(None),
    };
    // `{-9223372036854775808..9223372036854775807}`: the distance is `u64::MAX`.
    let n = (a.abs_diff(b) / step).saturating_add(1);
    if n > BRACE_MAX as u64 {
        return Err(Error::Unsupported(BRACE_TOO_MANY));
    }
    // `{01..10}`: as wide as the wider end written with a leading zero.
    let padded = |x: &str| {
        let d = x.strip_prefix('-').unwrap_or(x);
        d.len() > 1 && d.starts_with('0')
    };
    let width = if !letters && (padded(f[0]) || padded(f[1])) {
        f[0].len().max(f[1].len())
    } else {
        0
    };
    // 20 bytes: the longest `i64`.
    let each = width.max(20) + BRACE_WORD_COST;
    if (n as usize).saturating_mul(each) > budget {
        return Err(Error::Unsupported(BRACE_TOO_BIG));
    }
    let mut out = Vec::with_capacity(n as usize);
    let step = if a <= b {
        step as i128
    } else {
        -(step as i128)
    };
    for k in 0..n as i128 {
        let v = a as i128 + k * step;
        let mut s = String::new();
        if letters {
            s.push(v as u8 as char);
        } else {
            // Between the two `i64` ends: an `i64`.
            let d = alloc::format!("{}", (v as i64).unsigned_abs());
            if v < 0 {
                s.push('-');
            }
            let w = width.saturating_sub(s.len() + d.len());
            s.extend(core::iter::repeat_n('0', w));
            s.push_str(&d);
        }
        out.push(s);
    }
    Ok(Some(out))
}

/// A command's argument: `~` at its start, and in one that looks like an assignment
/// (`export PATH=~/bin:~/x`, `echo a=~`) after the `=` and after each `:`, as bash does
/// outside POSIX mode.
fn arg_tilde(w: &mut Word) {
    let eq = match w.parts.first() {
        Some(Part::Lit {
            text,
            quoted: false,
        }) => text.find('=').filter(|&i| {
            let name = text[..i].strip_suffix('+').unwrap_or(&text[..i]);
            valid_name(name)
        }),
        _ => None,
    };
    let has = w
        .parts
        .iter()
        .any(|p| matches!(p, Part::Lit { text, quoted: false } if text.contains('~')));
    let (Some(i), true) = (eq, has) else {
        return tilde(w, false);
    };
    let Some(Part::Lit { text, .. }) = w.parts.first_mut() else {
        return;
    };
    let rest = text.split_off(i + 1);
    let mut value = Word {
        parts: w.parts.split_off(1),
    };
    if !rest.is_empty() {
        value.parts.insert(
            0,
            Part::Lit {
                text: rest,
                quoted: false,
            },
        );
    }
    tilde(&mut value, true);
    // `NAME=` and what follows it stay one literal when no `~` was taken there.
    if let (
        Some(Part::Lit { text: name, .. }),
        Some(Part::Lit {
            text,
            quoted: false,
        }),
    ) = (w.parts.first_mut(), value.parts.first())
    {
        name.push_str(text);
        value.parts.remove(0);
    }
    w.parts.append(&mut value.parts);
}

/// Tilde expansion: a `~` at the start of the word, alone or before a `/`, is `$HOME`; in an
/// assignment's value (`assign`) also after each unquoted `:` (`PATH=~/bin:~/x`). `~user`
/// is left as it is (there are no users).
fn tilde(w: &mut Word, assign: bool) {
    let n = w.parts.len();
    let mut out: Vec<Part> = Vec::with_capacity(n + 1);
    for (k, p) in core::mem::take(&mut w.parts).into_iter().enumerate() {
        let Part::Lit {
            text,
            quoted: false,
        } = &p
        else {
            out.push(p);
            continue;
        };
        if !text.contains('~') || (k > 0 && !assign) {
            out.push(p);
            continue;
        }
        let last = k + 1 == n;
        let b = text.as_bytes();
        let mut from = 0;
        let mut i = 0;
        while i < b.len() {
            let at_start = if i == 0 {
                k == 0
                    || (assign
                        && matches!(out.last(), Some(Part::Lit { text, quoted: false }) if text.ends_with(':')))
            } else {
                assign && b[i - 1] == b':'
            };
            let ends = match b.get(i + 1) {
                None => last,
                Some(c) => *c == b'/' || (assign && *c == b':'),
            };
            if b[i] == b'~' && at_start && ends {
                if from < i {
                    out.push(Part::Lit {
                        text: String::from(&text[from..i]),
                        quoted: false,
                    });
                }
                out.push(Part::Home);
                from = i + 1;
            }
            if !assign {
                break;
            }
            i += 1;
        }
        if from == 0 {
            out.push(p);
        } else if from < text.len() {
            out.push(Part::Lit {
                text: String::from(&text[from..]),
                quoted: false,
            });
        }
    }
    w.parts = out;
}
