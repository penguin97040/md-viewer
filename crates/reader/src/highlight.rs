//! Syntax highlighting with syntect, mapped onto the chroma token classes the web reader's colours
//! are defined on. Same limits as v0.2, 256 KB per block and a 1 s budget, though the budget here is for
//! all the code in a section, and long lines are left plain.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

use crate::model::{ByteSpan, CodeToken, TokenClass as T};

const MAX_BYTES: usize = 256 * 1024;
/// The clock is only read between lines, because one can't be interrupted, and some take time in
/// proportion to the square of their length: 127 KB took up to 54 s. At this length the worst took 0.8 s.
const MAX_LINE_BYTES: usize = 8 * 1024;
const BUDGET: Duration = Duration::from_secs(1);

/// Time left to highlight one section of a document. The blocks in it share this, because a section
/// can be parsed on the interface thread and hold any number of blocks that are each just quick enough.
pub struct Budget(Duration);

impl Default for Budget {
    fn default() -> Self {
        Self(BUDGET)
    }
}

fn set() -> &'static SyntaxSet {
    static SET: OnceLock<SyntaxSet> = OnceLock::new();
    SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

/// Loads the grammars on a background thread, so the first code block does not stall.
pub fn prewarm() {
    let _ = set();
}

fn syntax(lang: &str) -> Option<&'static SyntaxReference> {
    let s = set();
    // Fences name languages in ways the bundled grammars do not list. TypeScript has no grammar
    // here, so it borrows JavaScript's.
    let lang = match lang {
        "ts" | "tsx" | "typescript" | "jsx" | "mjs" | "cjs" => "js",
        "shell" | "console" | "zsh" | "sh" => "bash",
        "golang" => "go",
        "py3" | "python3" => "python",
        "rs" => "rust",
        "yml" => "yaml",
        "c++" => "cpp",
        "objc" => "m",
        l => l,
    };
    s.find_syntax_by_token(lang).or_else(|| s.find_syntax_by_name(lang))
}

/// The token class for one TextMate scope, or `None` to look further down the stack.
fn class_of(scope: &str) -> Option<T> {
    let starts = |p: &str| scope == p || (scope.starts_with(p) && scope.as_bytes().get(p.len()) == Some(&b'.'));
    // Python docstrings are comments in the grammar and strings in chroma.
    Some(if scope.starts_with("comment.block.documentation") && scope.ends_with(".python") || scope.starts_with("punctuation.definition.comment.begin.documentation") {
        T::String
    } else if starts("comment") || starts("punctuation.definition.comment") {
        T::Comment
    } else if starts("meta.preprocessor") || starts("keyword.control.import.include") {
        T::CommentPreproc
    } else if starts("string.regexp") {
        T::StringRegex
    } else if starts("constant.character.escape") {
        T::StringEscape
    } else if starts("punctuation.definition.string") || starts("string") || starts("constant.character") {
        T::String
    } else if starts("constant.other.symbol") {
        T::StringSymbol
    } else if starts("constant.numeric") {
        T::Number
    } else if starts("constant.language") {
        T::KeywordConstant
    } else if starts("constant") || starts("support.constant") || starts("entity.name.constant") {
        T::NameConstant
    } else if starts("keyword.operator.word") || starts("keyword.operator.logical.python") {
        T::Operator
    } else if starts("keyword.operator") {
        T::Operator
    } else if starts("keyword.control.import") || starts("keyword.other.import") {
        T::KeywordNamespace
    } else if starts("keyword") {
        T::Keyword
    } else if starts("storage.type.function") || starts("storage.type.class") || starts("storage") {
        T::KeywordDeclaration
    } else if starts("support.type") {
        T::KeywordType
    } else if starts("entity.name.function") || starts("support.function.magic") {
        T::NameFunction
    } else if starts("support.function") || starts("variable.function.builtin") {
        T::NameBuiltin
    } else if starts("support.class") || starts("entity.name.class") || starts("entity.name.type") || starts("entity.name.struct") || starts("entity.name.enum") || starts("entity.other.inherited-class") {
        T::NameClass
    } else if starts("entity.name.namespace") || starts("entity.name.package") || starts("entity.name.module") {
        T::NameNamespace
    } else if starts("entity.name.tag") {
        T::NameTag
    } else if starts("entity.other.attribute-name") {
        T::NameAttribute
    } else if starts("entity.name.label") {
        T::NameLabel
    } else if starts("entity.name.decorator") || starts("meta.annotation") {
        T::NameDecorator
    } else if starts("variable.language") {
        T::NameBuiltinPseudo
    } else if starts("variable.other.member") || starts("variable.other.property") {
        T::NameProperty
    } else if starts("variable") || starts("entity.name") {
        T::Name
    } else if starts("markup.inserted") {
        T::GenericInserted
    } else if starts("markup.deleted") {
        T::GenericDeleted
    } else if starts("markup.heading") {
        T::GenericHeading
    } else if starts("markup.italic") {
        T::GenericEmph
    } else if starts("markup.bold") {
        T::GenericStrong
    } else if starts("invalid") {
        T::Error
    } else if starts("punctuation") {
        T::Punctuation
    } else {
        return None;
    })
}

thread_local! {
    static MEMO: RefCell<HashMap<Scope, Option<T>>> = RefCell::new(HashMap::new());
}

fn class_of_stack(stack: &ScopeStack) -> Option<T> {
    MEMO.with(|m| {
        let mut m = m.borrow_mut();
        for s in stack.as_slice().iter().rev() {
            let c = *m.entry(*s).or_insert_with(|| class_of(&s.build_string()));
            if c.is_some() {
                return c;
            }
        }
        None
    })
}

/// Tokens for one code block. `base` is the code's start in the flat text. Empty when the language
/// is unknown, the block or a line of it is too big, or highlighting runs over budget, as in the web
/// reader.
pub fn highlight(lang: &str, code: &str, base: u32, budget: &mut Budget) -> Vec<CodeToken> {
    if lang.is_empty() || code.len() > MAX_BYTES || budget.0.is_zero() || code.split('\n').any(|l| l.len() > MAX_LINE_BYTES) {
        return Vec::new();
    }
    let started = Instant::now();
    let tokens = tokens(lang, code, base, started + budget.0);
    budget.0 = budget.0.saturating_sub(started.elapsed());
    tokens
}

fn tokens(lang: &str, code: &str, base: u32, deadline: Instant) -> Vec<CodeToken> {
    let Some(syn) = syntax(lang) else { return Vec::new() };
    let s = set();
    let mut state = ParseState::new(syn);
    let mut stack = ScopeStack::new();
    let mut out: Vec<CodeToken> = Vec::new();
    let mut at = 0usize;
    for line in code.split_inclusive('\n') {
        if Instant::now() > deadline {
            return Vec::new();
        }
        let Ok(ops) = state.parse_line(line, s) else { return Vec::new() };
        let mut last = 0usize;
        let emit = |out: &mut Vec<CodeToken>, from: usize, to: usize, stack: &ScopeStack| {
            if from >= to {
                return;
            }
            let mut push = |x: usize, y: usize, class: T| {
                let (a, b) = (base + (at + x) as u32, base + (at + y) as u32);
                match out.last_mut() {
                    Some(t) if t.class == class && t.span.end == a => t.span.end = b,
                    _ => out.push(CodeToken { span: ByteSpan::new(a, b), class }),
                }
            };
            if let Some(class) = class_of_stack(stack) {
                push(from, to, class);
                return;
            }
            // Grammars leave plain identifiers and some punctuation unscoped, where chroma says
            // Name and Punctuation, which have colours of their own.
            let seg = &line[from..to];
            let mut i = 0;
            for (word_like, chunk) in split_plain(seg) {
                if !chunk.trim().is_empty() {
                    push(from + i, from + i + chunk.len(), if word_like { T::Name } else { T::Punctuation });
                }
                i += chunk.len();
            }
        };
        for (pos, op) in ops {
            emit(&mut out, last, pos, &stack);
            last = pos;
            if stack.apply(&op).is_err() {
                return Vec::new();
            }
        }
        emit(&mut out, last, line.len(), &stack);
        at += line.len();
    }
    // Stay within the flat text: the block's final newline is not in `code` when the source had
    // none, and tokens may run to its very end.
    let end = base + code.len() as u32;
    out.retain_mut(|t| {
        t.span.end = t.span.end.min(end);
        !t.span.is_empty()
    });
    out
}

/// Splits unscoped text into runs of identifier characters and everything else.
fn split_plain(s: &str) -> Vec<(bool, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut cur = None;
    for (i, c) in s.char_indices() {
        let w = c.is_alphanumeric() || c == '_';
        if cur.is_some_and(|x| x != w) {
            out.push((cur.expect("run"), &s[start..i]));
            start = i;
        }
        cur = Some(w);
    }
    if let Some(w) = cur {
        out.push((w, &s[start..]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn classes(lang: &str, code: &str) -> Vec<(String, T)> {
        highlight(lang, code, 0, &mut Budget::default()).into_iter().map(|t| (code[t.span.range()].to_string(), t.class)).collect()
    }

    #[test]
    fn go_function() {
        let c = classes("go", "func main() {}\n");
        assert!(c.iter().any(|(s, k)| s == "func" && matches!(k, T::Keyword | T::KeywordDeclaration)), "{c:?}");
        assert!(c.iter().any(|(s, k)| s == "main" && *k == T::NameFunction), "{c:?}");
    }

    #[test]
    fn strings_and_comments() {
        let c = classes("js", "// note\nconst a = 'x';\n");
        assert!(c.iter().any(|(s, k)| s.starts_with("// note") && *k == T::Comment), "{c:?}");
        assert!(c.iter().any(|(s, k)| s == "'x'" && *k == T::String), "{c:?}");
    }

    #[test]
    fn unknown_language_and_oversize_are_plain() {
        assert!(classes("nosuchlanguage", "x").is_empty());
        assert!(classes("", "x").is_empty());
        assert!(classes("js", &"x\n".repeat(MAX_BYTES / 2 + 1)).is_empty());
    }

    #[test]
    fn a_line_too_long_to_time_is_plain() {
        let list = |n: usize| format!("[{}1]", "1,".repeat(n));
        assert!(!classes("json", &list(MAX_LINE_BYTES / 2 - 2)).is_empty(), "a long line of data keeps its colours");
        assert!(classes("json", &list(MAX_LINE_BYTES / 2)).is_empty());
        // Each of these ran for 10 to 54 seconds.
        let t = Instant::now();
        for (lang, part) in [("erlang", "0"), ("r", "a.b"), ("bash", "\"\\"), ("cpp", "a(")] {
            assert!(classes(lang, &format!("x\n{}\ny", part.repeat((127 << 10) / part.len()))).is_empty(), "{lang}");
        }
        assert!(t.elapsed() < BUDGET);
    }

    #[test]
    fn blocks_share_the_budget_of_their_section() {
        let mut budget = Budget::default();
        assert!(!highlight("js", "const a = 1;", 0, &mut budget).is_empty());
        assert!(budget.0 < BUDGET, "time taken comes off");
        budget.0 = Duration::ZERO;
        assert!(highlight("js", "const a = 1;", 0, &mut budget).is_empty(), "nothing left for the next");
        // Eighteen blocks that each took a third of a second: six seconds for one small section.
        let section = format!("```cs\n{}\n```\n\n", "a".repeat(900)).repeat(18);
        let (coloured, blocks) = {
            let c = crate::parse::parse_section(&section, 0, 0, &Default::default(), &[], true);
            let coloured = c.blocks.iter().filter(|b| matches!(b, crate::model::Block::Code(c) if !c.tokens.is_empty())).count();
            (coloured, c.blocks.len())
        };
        assert!(blocks == 18 && coloured < blocks, "{coloured} of {blocks}");
    }

    #[test]
    fn offsets_include_the_base() {
        let t = highlight("js", "'x'", 10, &mut Budget::default());
        assert_eq!(t[0].span, ByteSpan::new(10, 13));
    }
}
