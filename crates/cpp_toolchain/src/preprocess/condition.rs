//! `#if`, evaluated the way a preprocessor evaluates it — including the parts that are not obvious.
//!
//! # Why this is not the expression grammar
//!
//! A conditional directive's expression looks like C++ and is not:
//!
//! * **`defined` is an operator here and nothing anywhere else.** Its operand is *not* macro-expanded,
//!   and `defined X` without parentheses is legal — so it cannot be handled by expanding first or by
//!   reusing a function-call rule.
//! * **An undefined identifier is `0`, not an error.** `#if FOO` with no `FOO` is false, silently. The
//!   whole feature-flag idiom depends on it.
//! * **Arithmetic is on `intmax_t`/`uintmax_t`**, not on the types written, and division by zero is
//!   defined to be a diagnosed error rather than a trap.
//! * **`true` and `false` are not keywords**; in a conditional they are just identifiers, and are `0`
//!   unless a macro defines them.
//!
//! So the tokens are read here, by a small recursive-descent parser over the directive's tokens.
//!
//! # Three values, not two
//!
//! [`Value::Unknown`] is not an approximation of `true` or `false` — it is the honest answer for the
//! case that dominates real code:
//!
//! ```text
//! #if _MSC_VER > 1900        // what is _MSC_VER on this machine? Not "0".
//! #if __cplusplus >= 202002L // depends which -std the build actually used.
//! ```
//!
//! A consumer that folded `Unknown` into `false` would grey out code that is being compiled, and one
//! that folded it into `true` would grey out the other half. Both are wrong, and both are worse than
//! saying "I do not know", so the caller gets to decide what to do about it.

use crate::expand;
use crate::macros;
use cpp_parser::LexerConfig;
use cpp_parser::is_keyword;
use cpp_parser::lex;
use cpp_parser::{CppTokenKind, SourceRange};

use crate::token::is_trivia;
use crate::{macros::MacroDef, token::Token};

/// **Is this name one of the preprocessor's builtin operators** — the ones whose operand is not an expression?
///
/// The list is the standard's plus the two extensions every real compiler has, and it exists in one place because
/// three layers have to agree about it: the expander (which must not expand the operand), the parser (which must not
/// read it as an expression), and the evaluator (which asks the table about it).
///
/// `__has_include_next` is separate from `__has_include` rather than a flag, because the two ask **different
/// questions**: "is this header findable from here" and "is it findable *after* the directory this file was found
/// in". A table that answers the first cannot answer the second, and folding them together would make a `#if` decide
/// on the wrong search.
pub fn is_a_builtin_operator(name: &str) -> bool {
    matches!(
        name,
        "__has_include"
            | "__has_include_next"
            | "__has_cpp_attribute"
            | "__has_builtin"
            | "__has_feature"
            | "__has_extension"
            | "__has_attribute"
            | "__has_declspec_attribute"
            | "__is_identifier"
    )
}

/// **Is this spelling a keyword?** — the lexer's own answer, for a caller that holds a name as text.
///
/// `#define int …` is ill-formed, and MSVC`s `xkeycheck.h` writes exactly that inside `#if defined(int)` to diagnose
/// the mistake; the name arrives as text there, so the answer has to exist without a token.
pub fn a_keyword_name(name: &str) -> bool {
    let (tokens, errors) = lex(name, &LexerConfig::default());
    if !errors.is_empty() {
        return false;
    }
    let mut significant = tokens.iter().filter(|token| {
        !matches!(
            token.kind,
            CppTokenKind::Whitespace
                | CppTokenKind::Newline
                | CppTokenKind::LineComment
                | CppTokenKind::BlockComment
        )
    });
    match (significant.next(), significant.next()) {
        (Some(token), None) => is_keyword(token.kind),
        _ => false,
    }
}

/// The value of a conditional expression, or the reason there is not one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Value {
    /// A number. All arithmetic in a conditional is on `intmax_t`.
    Known(i128),
    /// The answer depends on something not known here: a macro whose value cannot be read, an
    /// identifier that is defined but not as a number, an operand that failed to parse.
    Unknown,
}

impl Value {
    /// Is the expression true?
    ///
    /// `#if` is true when its value is non-zero, so this is the whole use of an evaluated condition.
    pub fn is_true(self) -> Option<bool> {
        match self {
            Value::Known(value) => Some(value != 0),
            Value::Unknown => None,
        }
    }

    pub fn known(self) -> Option<i128> {
        match self {
            Value::Known(value) => Some(value),
            Value::Unknown => None,
        }
    }
}

/// Why a condition could not be parsed.
///
/// Not an error the user should see. A condition that does not parse means the region's visibility is
/// unknown, which is the normal state of a file being typed — `#if ` with the cursor after it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EvalError {
    /// The tokens ended in the middle of an expression.
    UnexpectedEnd,
    /// A token appeared where an operand was expected.
    ExpectedOperand { found: CppTokenKind },
    /// An operator was left without its right-hand side.
    ExpectedOperator { found: CppTokenKind },
    /// Tokens were left over after a complete expression.
    TrailingTokens { count: usize },
    /// `defined` was not followed by a name.
    ExpectedDefinedName,
    /// An unterminated `(`.
    UnclosedParenthesis,
}

/// One node of a parsed condition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConditionExpr {
    /// A literal.
    Number(i128),
    /// `defined(NAME)` or `defined NAME`.
    Defined(Box<str>),
    /// An identifier that is not `defined`: a macro to expand, or a name that is `0`.
    Identifier(Box<str>),
    /// A parenthesised expression. Kept as a node so that evaluation re-parses nothing.
    Group(Box<ConditionExpr>),
    /// **A builtin operator whose operand is not a name** — `__has_include(<vector>)`, `__has_builtin(__make_integer_seq)`.
    ///
    /// A node of its own rather than an [`ConditionExpr::Identifier`] because the operand is **not expanded and not
    /// read as an expression**: `<vector>` is not a token sequence a condition grammar can parse, and `__make_integer_seq`
    /// is a name-*spelling* to be asked about, not a macro to look up. `expand_condition` already keeps an operator's
    /// parenthesised operand verbatim (that is what makes `defined (FOO)` work); this is where the evaluator reads it.
    ///
    /// The operand keeps its **original spelling** — angle brackets and quotes included — because the question
    /// `__has_include` asks is about a file name, and `vector` without its brackets is not a name any search path can
    /// be asked about.
    Builtin { name: Box<str>, operand: Box<str> },
    Unary {
        op: UnaryOp,
        operand: Box<ConditionExpr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<ConditionExpr>,
        right: Box<ConditionExpr>,
    },
    Conditional {
        condition: Box<ConditionExpr>,
        then_value: Box<ConditionExpr>,
        else_value: Box<ConditionExpr>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Plus,
    Minus,
    LogicalNot,
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Multiply,
    Divide,
    Remainder,
    Add,
    Subtract,
    ShiftLeft,
    ShiftRight,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    Equal,
    NotEqual,
    BitAnd,
    BitXor,
    BitOr,
    LogicalAnd,
    LogicalOr,
}

/// What a table has to say about one name.
///
/// Three answers rather than an `Option`, because the two ways of *not* having a name are different
/// answers and folding them together is how a wrong answer gets produced:
///
/// ```text
/// #ifdef _WIN32      with _WIN32 nowhere in the table
///   Undefined   — this table has read everything there is, and _WIN32 is not defined: false.
///   Unanswered  — this table has read a file, or an index, and _WIN32 may be defined elsewhere
///                 (the compiler predefines it): the honest answer is `Value::Unknown`.
/// ```
///
/// A table built from *one file's own directives* knows everything that file says and nothing about
/// what its `#include`s brought in, so which variant it returns is a statement about the table, not
/// about the name. See [`MacroValues`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup<'a> {
    /// Defined, with the definition: `defined(NAME)` is true, and its body may give a value.
    Defined(&'a MacroDef),
    /// Defined, and this table does not hold the body — so `defined(NAME)` is true and the *value* is
    /// not known. `#define NAME` and `#define NAME 1` are the same answer here, and a condition that
    /// asks for the value (`#if NAME == 1`) comes out [`Value::Unknown`] rather than as a guess.
    ///
    /// This is what an **index** can say about a name: a summary stores macro facts without bodies
    /// (see `MacroFact`), so "is this a macro here" is answerable and "what is its value" is not.
    DefinedWithoutAValue,
    /// Certainly not defined: the standard's `0`, and `defined(NAME)` is false.
    Undefined,
    /// Not known from here — neither `0` nor false, so the condition becomes [`Value::Unknown`].
    Unanswered,
}

impl<'a> Lookup<'a> {
    /// The body, when this table holds one: what an expansion pastes, and what a value is read from.
    ///
    /// `None` for the other three answers, for the same reason in each case: there is nothing to paste, and
    /// pasting nothing would delete the use rather than leave it in place.
    pub fn definition(self) -> Option<&'a MacroDef> {
        match self {
            Lookup::Defined(definition) => Some(definition),
            Lookup::DefinedWithoutAValue | Lookup::Undefined | Lookup::Unanswered => None,
        }
    }

    /// Is the name certainly a macro? The question `defined(NAME)`, `#ifdef` and `#ifndef` ask.
    ///
    /// `None` when the table cannot say — the answer that must not be folded into `false`.
    pub fn is_defined(self) -> Option<bool> {
        match self {
            Lookup::Defined(_) | Lookup::DefinedWithoutAValue => Some(true),
            Lookup::Undefined => Some(false),
            Lookup::Unanswered => None,
        }
    }
}

/// Look up macros while evaluating.
///
/// A trait rather than a `&MacroTable` because evaluation happens in more than one place with
/// different tables: over a file's own directives, over a file's directives plus everything its
/// includes brought in, and — at query time — over what a compiler predefines. The evaluator should
/// not have to know which, and [`Lookup`] is what lets each of them answer at its own strength: the
/// **answer** carries whether the table is speaking about a name it read or about one it never saw, so
/// no caller has to decide that on the table's behalf.
pub trait MacroValues {
    /// What this table knows about `name` at the position being evaluated.
    fn lookup(&self, name: &str) -> Lookup<'_>;

    /// **The value of a builtin operator this table knows how to answer** — `__has_include` and its relatives.
    ///
    /// The operators the preprocessor cannot answer from the macro table alone, because their operand is a **file**
    /// or a language feature rather than a name. `name` is the operator as written (`__has_include`,
    /// `__has_include_next`, `__has_cpp_attribute`, `__has_builtin`, `__has_feature`), `operand` is its argument with
    /// the surrounding parentheses already removed and trivia dropped, and the answer is `None` for an operator this
    /// table cannot speak about — which the evaluator turns into [`Value::Unknown`] rather than into `0`.
    ///
    /// # Why the default is `None` and not `0`
    ///
    /// `__has_include(<vector>)` is **false** when the header is genuinely absent and **unknown** when nobody looked.
    /// A table with no include search paths (a test, a single buffer) is the second case: answering `false` there is
    /// the confident-wrong answer this whole layer is written to avoid, and it reads the `#if` branch the compiler
    /// does not take.
    fn builtin_operator(&self, name: &str, operand: &str) -> Option<Value> {
        let _ = (name, operand);
        None
    }

    /// **Does this table know every name a compilation defines?** — the difference between [`Lookup::Undefined`] and
    /// [`Lookup::Unanswered`] for a name the table has never seen.
    ///
    /// A table built from the compiler's own predefines plus the command line is complete: a name it does not hold is
    /// not defined, and `#if NAME` is `0`. A table built by a walk that has read only part of a program is not, and
    /// the honest answer there is [`Lookup::Unanswered`] — the name may be defined in a file the walk has not reached.
    /// [`crate::Marked::is_incomplete`] is the flag; this is how a consumer that holds only `&dyn MacroValues` asks it,
    /// which is what `cache::env::Over` needs before it turns an absent name into `0`.
    fn is_complete(&self) -> bool {
        true
    }
}

/// A table that defines nothing, so every identifier is `0`.
///
/// The useful default: `#if FOO` in a file with no macros at all is `0` by the standard, and a caller
/// evaluating a condition with no context should get that answer rather than `Unknown`.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoMacros;

impl MacroValues for NoMacros {
    fn lookup(&self, _name: &str) -> Lookup<'_> {
        Lookup::Undefined
    }
}

impl MacroValues for macros::MacroTable {
    fn lookup(&self, name: &str) -> Lookup<'_> {
        self.get(name).map_or(Lookup::Undefined, Lookup::Defined)
    }
}

/// Parse a condition from the tokens that follow `#if` or `#elif`.
pub fn parse_condition(tokens: &[Token]) -> Result<ConditionExpr, EvalError> {
    let mut parser = Parser { tokens, index: 0 };
    let expr = parser.conditional()?;

    if parser.index < tokens.len() {
        return Err(EvalError::TrailingTokens {
            count: tokens.len() - parser.index,
        });
    }

    Ok(expr)
}

/// Parse and evaluate in one step.
///
/// A condition that does not parse is [`Value::Unknown`] rather than an error, because that is what
/// the answer means to every caller: this region's visibility cannot be decided.
pub fn evaluate(tokens: &[Token], macros: &impl MacroValues) -> Value {
    // **Macro replacement happens before the expression is read**, and that is what makes a *function-like* macro in
    // a condition work at all: `#if WINAPI_FAMILY_PARTITION (WINAPI_PARTITION_APP)` is a call, the condition grammar
    // has no call production, and by the time an expression is read it is `((WINAPI_FAMILY & 0x2) == 0x2)`. Reading
    // the unexpanded tokens answered `Unknown` for every guard written that way — which is most of the Windows
    // headers, and the reason `STDMETHOD` never reached `commdlg.h`.
    let expanded = expand_condition(tokens, macros);

    match parse_condition(&expanded) {
        Ok(expr) => eval(&expr, macros),
        Err(_) => Value::Unknown,
    }
}

/// [`evaluate`], and **whether the parsed expression may be kept**.
///
/// The second half is `Some(expression)` when the parse can be reused for any macro state: macro replacement left
/// the tokens unchanged, so `expand_condition` would produce exactly these tokens again and `parse_condition`
/// exactly this expression. `None` means the condition really does depend on the macros — a function-like call was
/// replaced — and the caller must not keep the expression, because the next call may expand to something else.
///
/// Returning the answer here rather than letting the caller compare token streams is what makes the check cheap:
/// the expander already knows where every token came from, and the question is only "was any of them not written
/// here". See [`Branch::parsed`] for why the unchanged case is the common one.
///
/// [`Branch::parsed`]: crate::Branch
pub fn evaluate_recording(
    tokens: &[Token],
    macros: &impl MacroValues,
) -> (Value, Option<ConditionExpr>) {
    let (expanded, unchanged) = expand_condition_recording(tokens, macros);
    match parse_condition(&expanded) {
        Ok(expr) => {
            let value = eval(&expr, macros);
            (value, unchanged.then_some(expr))
        }
        // **A parse failure is kept too**, by the caller: no macro state can make these tokens parse. The `None`
        // here is about the *expression*, and the caller records "fixed" separately — see `an_expression_holds`.
        Err(_) => (Value::Unknown, None),
    }
}

/// Expand a condition's tokens, leaving the operands of `defined` and `__has_include` **alone**.
///
/// That exception is the standard's, and it is load-bearing: `defined`'s operand is not replaced, so `defined (FOO)`
/// must reach the evaluator with the identifier the file wrote. Expanding it would turn "is the macro `FOO`
/// defined" into "is `1` defined" — a different question with a different answer.
fn expand_condition(tokens: &[Token], macros: &impl MacroValues) -> Vec<Token> {
    expand_condition_recording(tokens, macros).0
}

/// [`expand_condition`], and **whether the expansion was the identity**.
///
/// `true` means every token of the result was written in the condition itself — nothing was spliced in from a macro
/// body — so expanding again would produce this same sequence whatever the macros say, and the parse built from it
/// can be kept. That is the question the caller actually has, and it is answered here because the expander is the
/// only thing that knows: [`crate::preprocess::expand::ExpandedToken::origin`] already records where each token came
/// from, so this is a flag rather than a second comparison of two token streams.
///
/// **The `defined` operand is not an expansion**, deliberately: it is copied verbatim and is part of the condition's
/// own text, so it does not make the result depend on the macros — see the note below.
fn expand_condition_recording(tokens: &[Token], macros: &impl MacroValues) -> (Vec<Token>, bool) {
    let mut expanded: Vec<Token> = Vec::new();
    let mut run: Vec<Token> = Vec::new();
    let mut unchanged = true;
    let mut index = 0;

    while index < tokens.len() {
        let token = tokens[index].clone();

        let is_a_question_about_a_name = token.kind == CppTokenKind::Identifier
            && (token.text() == "defined" || is_a_builtin_operator(token.text()));

        if !is_a_question_about_a_name {
            run.push(token);
            index += 1;
            continue;
        }

        let (from_run, run_unchanged) = expand_a_run_recording(&run, macros);
        expanded.extend(from_run);
        unchanged &= run_unchanged;
        run.clear();
        expanded.push(token);
        index += 1;

        // Its parenthesised operand, verbatim.
        let mut depth = 0isize;
        while index < tokens.len() {
            let held = tokens[index].clone();
            if held.kind == CppTokenKind::LeftParen {
                depth += 1;
            } else if held.kind == CppTokenKind::RightParen {
                depth -= 1;
            }

            expanded.push(held);
            index += 1;

            if depth == 0 {
                break;
            }
        }
    }

    let (from_run, run_unchanged) = expand_a_run_recording(&run, macros);
    expanded.extend(from_run);
    unchanged &= run_unchanged;
    (expanded, unchanged)
}

/// Everything between two of those operands is ordinary macro replacement, and whether any token came out of a
/// macro body.
fn expand_a_run_recording(tokens: &[Token], macros: &impl MacroValues) -> (Vec<Token>, bool) {
    if tokens.is_empty() {
        return (Vec::new(), true);
    }

    let expansion = expand::expand_with_budget(tokens, macros, EXPANSION_BUDGET);
    // **`Origin::Source` for every token is the identity.** An expansion that replaced a call yields tokens whose
    // origin is a macro body, or two tokens joined by `##` — anything but "exactly what was written here". So this
    // one flag covers the whole question without comparing texts.
    let unchanged = expansion
        .tokens
        .iter()
        .all(|expanded| matches!(expanded.origin, expand::Origin::Source));
    let tokens = expansion
        .tokens
        .into_iter()
        .map(|expanded| expanded.token)
        .collect();
    (tokens, unchanged)
}

/// Evaluate a parsed condition.
pub fn eval(expr: &ConditionExpr, macros: &impl MacroValues) -> Value {
    match expr {
        ConditionExpr::Number(value) => Value::Known(*value),
        // `defined` asks one question — is the name a macro — and the two ways of being a macro answer it
        // the same way. `Unanswered` is not `false`: see [`Lookup`].
        // **A keyword can never be a macro name**, so `defined(int)` is false wherever it is asked — see
        // [`a_keyword_name`]: no valid program defines one, and MSVC`s own header depends on the answer being false.
        ConditionExpr::Defined(name) if a_keyword_name(name) => Value::Known(0),
        ConditionExpr::Defined(name) => match macros.lookup(name).is_defined() {
            Some(defined) => Value::Known(i128::from(defined)),
            None => Value::Unknown,
        },
        ConditionExpr::Identifier(name) => match macros.lookup(name) {
            // Undefined is `0`. This is the rule the whole feature-flag idiom rests on, and it is not
            // an error, which is why it is a `Known` value and not `Unknown`.
            Lookup::Undefined => Value::Known(0),
            // A name that is a macro whose body this table does not hold: `#define FOO` and `#define FOO 1`
            // are the same answer here, and reading a value out of an empty body would be a guess.
            Lookup::DefinedWithoutAValue => Value::Unknown,
            Lookup::Defined(definition) => macro_value(definition, macros),
            // The name may be defined by something this table has not read, and the standard's `0` is a
            // statement about a *complete* input. So: not known, rather than not defined.
            Lookup::Unanswered => Value::Unknown,
        },
        ConditionExpr::Group(inner) => eval(inner, macros),
        // **A builtin operator**, whose answer is the table's to give. `None` from the table — nobody can be asked,
        // a search path nobody has — is `Unknown`, never `false`: `__has_include(<vector>)` answering `false` on a
        // machine that simply did not look is the confident-wrong answer that reads the wrong branch, and the whole
        // point of the operator is to tell those two apart.
        ConditionExpr::Builtin { name, operand } => macros
            .builtin_operator(name, operand)
            .unwrap_or(Value::Unknown),
        ConditionExpr::Unary { op, operand } => {
            let Some(value) = eval(operand, macros).known() else {
                return Value::Unknown;
            };
            Value::Known(match op {
                UnaryOp::Plus => value,
                UnaryOp::Minus => value.wrapping_neg(),
                UnaryOp::LogicalNot => i128::from(value == 0),
                UnaryOp::BitNot => !value,
            })
        }
        // `&&` and `||` short-circuit, and that is observable: `#if defined(X) && X > 2` is legal
        // even when `X` is undefined, because the right side is never evaluated.
        //
        // **And an undecidable side does not make the whole expression undecidable when the other side decides
        // it.** `Unknown || 1` is true whichever way the unknown falls, and `Unknown && 0` is false — answering
        // `Unknown` for those was not conservative but wrong, and it is what kept hedley's definitions out of the
        // cook: every `JSON_HEDLEY_LIKELY`/`UNLIKELY` block is guarded by
        //
        // ```c
        // #if (JSON_HEDLEY_HAS_BUILTIN(__builtin_expect_with_probability) && !defined(JSON_HEDLEY_PGI_VERSION)) \
        //     || JSON_HEDLEY_GCC_VERSION_CHECK(9,0,0) || JSON_HEDLEY_MCST_LCC_VERSION_CHECK(1,25,10)
        // ```
        //
        // where `__has_builtin` is a question about the compiler that the cook answers `Unknown` (truthfully — it has
        // no table of builtins), and the version check is a fact. The whole condition answered `Unknown`, the walk
        // took the branch it does not take for `#else`, and 95 of nlohmann/json's test files lost `JSON_HEDLEY_LIKELY`
        // (`docs/worklog.md`). The short circuit is kept where it matters — a side that *decides* the operator is
        // still not read when the other side decides it — and the reading of both sides only happens where neither
        // settles it alone.
        ConditionExpr::Binary {
            op: BinaryOp::LogicalAnd,
            left,
            right,
        } => match eval(left, macros).is_true() {
            Some(false) => Value::Known(0),
            Some(true) => match eval(right, macros).is_true() {
                Some(value) => Value::Known(i128::from(value)),
                None => Value::Unknown,
            },
            // The left side is undecidable; only a definite `false` on the right settles it.
            None => match eval(right, macros).is_true() {
                Some(false) => Value::Known(0),
                _ => Value::Unknown,
            },
        },
        ConditionExpr::Binary {
            op: BinaryOp::LogicalOr,
            left,
            right,
        } => match eval(left, macros).is_true() {
            Some(true) => Value::Known(1),
            Some(false) => match eval(right, macros).is_true() {
                Some(value) => Value::Known(i128::from(value)),
                None => Value::Unknown,
            },
            // The left side is undecidable; only a definite `true` on the right settles it.
            None => match eval(right, macros).is_true() {
                Some(true) => Value::Known(1),
                _ => Value::Unknown,
            },
        },
        ConditionExpr::Binary { op, left, right } => {
            let (Some(left), Some(right)) =
                (eval(left, macros).known(), eval(right, macros).known())
            else {
                return Value::Unknown;
            };
            eval_binary(*op, left, right)
        }
        ConditionExpr::Conditional {
            condition,
            then_value,
            else_value,
        } => match eval(condition, macros).is_true() {
            Some(true) => eval(then_value, macros),
            Some(false) => eval(else_value, macros),
            // Both branches are evaluated only when neither can be ruled out — which is the same rule
            // the visibility layer applies to an `#if`/`#else` pair, one level down.
            None => {
                let then = eval(then_value, macros);
                let otherwise = eval(else_value, macros);
                match (then.known(), otherwise.known()) {
                    (Some(a), Some(b)) if a == b => Value::Known(a),
                    _ => Value::Unknown,
                }
            }
        },
    }
}

/// The numeric value of a defined macro.
///
/// A macro whose body is a single number is that number. Anything else — an empty body, an expression,
/// a string — is `Unknown`: the standard says the macro is *expanded* and the result re-read, and
/// doing that properly is the expansion engine's job, not this evaluator's. Guessing here would be
/// worse than not answering, because `#if FOO` deciding "true" on no evidence would visibly compile
/// the wrong branch.
/// How many tokens a macro body may expand to before the answer becomes `Unknown`.
///
/// A body is expanded to evaluate it, and a definition that is **self-referential** (`#define A A`, which real
/// headers do write by accident) never stops. The expander carries its own depth cap; this is the other half — how
/// much *output* is still an answer rather than a runaway.
const EXPANSION_BUDGET: usize = 4096;

/// What a **definition** contributes to a condition.
///
/// `#if FOO` asks what `FOO` is, and the answer is its body — **expanded first**, because a body is an expression
/// like any other: `#define FAMILY (PART_DESKTOP | PART_APP)` is an operator and two more names,
/// `#define WINAPI_FAMILY WINAPI_FAMILY_DESKTOP_APP` is another name. Reading a single integer literal out of the
/// body — which is what this did — answers `Unknown` for everything else, and the Windows and libstdc++ headers are
/// full of those: it is what made `#if WINAPI_FAMILY_PARTITION (WINAPI_PARTITION_APP)` undecidable and kept
/// `STDMETHOD` out of `commdlg.h`.
///
/// The expander does the nesting, so this stays one step: it resolves `FAMILY`'s two names, and its own depth cap
/// and budget are what stop a self-referential definition. A body that still names **its own macro** afterwards is
/// `Unknown` — a preprocessor does not expand a name inside its own body, and saying so here is what keeps that
/// rule from becoming a hang.
fn macro_value(definition: &MacroDef, macros: &impl MacroValues) -> Value {
    // **A body of one integer literal is a value, whatever the macros say**, so it is read once and kept. This is
    // the shape almost every condition's macro has — `#define _MSC_VER 1930`, `#define WINAPI_FAMILY 100` — and
    // without this the whole of `macro_value` ran on every evaluation: a `Vec<Token>` built from the body, a clone of
    // every token (each owning a `Box<str>`), an `expand_with_budget` traversal, and then a re-parse of the result.
    //
    // `definitions_of` already parses each `#define` once per file, and this is the same rule one level further in:
    // a *value* read out of a definition is a property of the definition.
    //
    // Nothing about the macro state can change the answer, which is the whole reason it may be kept: one integer
    // literal is `IntegerLiteral` whether or not any macro is defined. A body that is anything else — a name, an
    // expression, a function-like macro — is not cached, and every one of those still goes the long way, because
    // their value really can depend on the table.
    if let Some(held) = definition.value.get() {
        return match held {
            Some(value) => Value::Known(*value),
            None => Value::Unknown,
        };
    }

    let body: Vec<Token> = definition.body.significant().cloned().collect();

    // `#define FOO` with an empty body: `#if FOO` is a syntax error in a real preprocessor, and `Unknown` is what
    // keeps the caller quiet about it.
    if body.is_empty() {
        return Value::Unknown;
    }

    // **The one case that can be decided from the body alone**, checked before anything is expanded — and the answer
    // is stored, so the next evaluation of this definition does not reach here at all.
    if definition.params.is_none()
        && let [only] = body.as_slice()
        && let Some(value) = condition_integer_value(only)
    {
        let _ = definition.value.set(Some(value));
        return Value::Known(value);
    }

    let expanded = expand::expand_with_budget(&body, macros, EXPANSION_BUDGET);
    let tokens: Vec<Token> = expanded
        .tokens
        .into_iter()
        .map(|expanded| expanded.token)
        .collect();

    if tokens
        .iter()
        .any(|token| token.kind == CppTokenKind::Identifier && token.text() == &*definition.name)
    {
        return Value::Unknown;
    }

    // What came back should be a number: `3`, `0x2`, or an expression of them. Anything else — a type, a string, a
    // call that did not expand — is not a value, and `Unknown` is the answer that costs a reading rather than
    // making one up.
    let mut significant = tokens.iter().filter(|token| !is_trivia(token.kind));
    let Some(first) = significant.next() else {
        return Value::Unknown;
    };

    if significant.next().is_none()
        && let Some(value) = condition_integer_value(first)
    {
        return Value::Known(value);
    }

    evaluate(&tokens, macros)
}

fn eval_binary(op: BinaryOp, left: i128, right: i128) -> Value {
    let value = match op {
        BinaryOp::Multiply => left.wrapping_mul(right),
        // Division by zero in a conditional is a diagnosed error in the standard. There is no error
        // channel here, so it becomes `Unknown`, which has the same effect on the caller — the region
        // cannot be decided — without inventing a value.
        BinaryOp::Divide => match left.checked_div(right) {
            Some(value) => value,
            None => return Value::Unknown,
        },
        BinaryOp::Remainder => match left.checked_rem(right) {
            Some(value) => value,
            None => return Value::Unknown,
        },
        BinaryOp::Add => left.wrapping_add(right),
        BinaryOp::Subtract => left.wrapping_sub(right),
        // A shift past the width is undefined in C; saturating keeps it total without pretending the
        // result is meaningful, because the result of the *comparison* is usually what is asked.
        BinaryOp::ShiftLeft => left.wrapping_shl(right.clamp(0, 127) as u32),
        BinaryOp::ShiftRight => left.wrapping_shr(right.clamp(0, 127) as u32),
        BinaryOp::Less => i128::from(left < right),
        BinaryOp::LessEqual => i128::from(left <= right),
        BinaryOp::Greater => i128::from(left > right),
        BinaryOp::GreaterEqual => i128::from(left >= right),
        BinaryOp::Equal => i128::from(left == right),
        BinaryOp::NotEqual => i128::from(left != right),
        BinaryOp::BitAnd => left & right,
        BinaryOp::BitXor => left ^ right,
        BinaryOp::BitOr => left | right,
        // Handled by the short-circuiting arms above; reaching here means an operand was not a plain
        // number, which `&&`/`||` do not care about.
        BinaryOp::LogicalAnd => i128::from(left != 0 && right != 0),
        BinaryOp::LogicalOr => i128::from(left != 0 || right != 0),
    };

    Value::Known(value)
}

/// The Microsoft C integer-literal suffixes, longest first.
///
/// The lexer classifies a literal such as `9223372036854775807i64` as a user-defined literal
/// because the suffix is not standard C++. The Windows SDK uses these suffixes for its limit
/// macros, so a conditional expression has to recognize them as integers.
const MICROSOFT_INTEGER_SUFFIXES: [&str; 8] =
    ["ui64", "i64", "ui32", "i32", "ui16", "i16", "ui8", "i8"];

/// The spelling before a Microsoft integer suffix, if the text ends with one.
///
/// Case-insensitive, matching the compiler. Longest first matters because `ui64` ends with
/// `i64`, and likewise for the other unsigned forms.
fn strip_microsoft_integer_suffix(text: &str) -> Option<&str> {
    MICROSOFT_INTEGER_SUFFIXES.iter().find_map(|suffix| {
        let start = text.len().checked_sub(suffix.len())?;
        text.get(start..)
            .filter(|tail| tail.eq_ignore_ascii_case(suffix))
            .map(|_| &text[..start])
    })
}

/// Read an integer literal, C-style: decimal, octal, hexadecimal, binary, with digit separators and
/// an integer suffix.
///
/// Not `str::parse`, because `0x10`, `010`, `0b1010` and `1'000` are all valid and only the first
/// would be recognised. The suffix (`u`, `l`, `ll`, and combinations, plus Microsoft's `i8`, `i16`,
/// `i32`, `i64`, and `ui8`, `ui16`, `ui32`, `ui64`) is accepted and discarded: a conditional does
/// not care, and refusing to read `1LL` would make a common spelling unevaluable.
pub fn parse_integer(text: &str) -> Option<i128> {
    let cleaned: String = text.chars().filter(|c| *c != '\'').collect();
    let body = strip_microsoft_integer_suffix(&cleaned).unwrap_or(&cleaned);
    let body = body.trim_end_matches(['u', 'U', 'l', 'L']);

    if body.is_empty() {
        return None;
    }

    let (digits, radix) =
        if let Some(rest) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
            (rest, 16)
        } else if let Some(rest) = body.strip_prefix("0b").or_else(|| body.strip_prefix("0B")) {
            (rest, 2)
        } else if body.len() > 1 && body.starts_with('0') {
            (&body[1..], 8)
        } else {
            (body, 10)
        };

    i128::from_str_radix(digits, radix).ok()
}

/// The value of a token that is an integer for a conditional expression.
///
/// The lexer produces standard integer literals as `IntegerLiteral` and literals ending in a
/// Microsoft integer suffix as `UserDefinedLiteral`. Only the known Microsoft suffixes count as
/// integers here; any other user-defined suffix remains unreadable rather than becoming a guess.
fn condition_integer_value(token: &Token) -> Option<i128> {
    match token.kind {
        CppTokenKind::IntegerLiteral => parse_integer(token.text()),
        CppTokenKind::UserDefinedLiteral => {
            strip_microsoft_integer_suffix(token.text())?;
            parse_integer(token.text())
        }
        _ => None,
    }
}

/// A recursive-descent reader for a conditional's tokens.
///
/// The precedences are C's, from loosest to tightest, which is why the entry point is the conditional
/// operator and the bottom of the chain is a primary.
struct Parser<'a> {
    tokens: &'a [Token],
    index: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.index)
    }

    fn kind(&self) -> Option<CppTokenKind> {
        self.peek().map(|token| token.kind)
    }

    /// **The operator at the cursor**, with the `>`-family spellings the lexer broke up put back together.
    ///
    /// Returns the kind and how many tokens it spans. A `#if` is a parser like any other and it works **above**
    /// the preprocessor, so the tokens it reads were split at the end of maximal munch: `>>`, `>=` and `>>=` arrive
    /// in pieces. See [`cpp_parser::CppParser::joined_operator_at_the_cursor`], which asks the same question of
    /// the same stream — one rule, two readers, and this is the second copy the compiler cannot check.
    ///
    /// **Reading them unjoined is not a missing optimisation, it is a wrong branch**, which is the one failure this
    /// layer must not have:
    ///
    /// ```text
    /// #if (16 >> 2) == 4     the `>>` was two greater-thans, the chain never reduced, the condition came out
    ///                        **false**, and the #else branch was the one cooked
    /// ```
    ///
    /// A `#if` that takes the wrong branch hands every layer above it a program nobody compiled — the plan's §1,
    /// "输入错了就是错了". Adjacency is by byte offset, so `a > > b` stays two greater-thans.
    fn operator(&self) -> (Option<CppTokenKind>, usize) {
        let Some(first) = self.peek() else {
            return (None, 0);
        };
        if first.kind != CppTokenKind::Greater {
            return (Some(first.kind), 1);
        }

        let touches =
            |left: &Token, right: &Token| left.range.end_offset() == right.range.start_offset;
        let second = self.tokens.get(self.index + 1);
        let third = self.tokens.get(self.index + 2);

        // The longest first, so `>` `>` `=` is not taken for a shift with a stray `=` after it.
        if let (Some(second), Some(third)) = (second, third)
            && second.kind == CppTokenKind::Greater
            && third.kind == CppTokenKind::Assign
            && touches(first, second)
            && touches(second, third)
        {
            return (Some(CppTokenKind::RightShiftAssign), 3);
        }

        if let Some(second) = second
            && touches(first, second)
        {
            match second.kind {
                CppTokenKind::Greater => return (Some(CppTokenKind::RightShift), 2),
                CppTokenKind::Assign => return (Some(CppTokenKind::GreaterEqual), 2),
                _ => {}
            }
        }

        (Some(CppTokenKind::Greater), 1)
    }

    fn bump(&mut self) -> Option<&'a Token> {
        let token = self.tokens.get(self.index);
        if token.is_some() {
            self.index += 1;
        }
        token
    }

    fn eat(&mut self, kind: CppTokenKind) -> bool {
        if self.kind() == Some(kind) {
            self.index += 1;
            true
        } else {
            false
        }
    }

    /// `a ? b : c`, right-associative.
    fn conditional(&mut self) -> Result<ConditionExpr, EvalError> {
        let condition = self.logical_or()?;
        if !self.eat(CppTokenKind::Question) {
            return Ok(condition);
        }

        let then_value = self.conditional()?;
        if !self.eat(CppTokenKind::Colon) {
            return Err(EvalError::ExpectedOperator {
                found: self.kind().unwrap_or(CppTokenKind::Eof),
            });
        }
        let else_value = self.conditional()?;

        Ok(ConditionExpr::Conditional {
            condition: Box::new(condition),
            then_value: Box::new(then_value),
            else_value: Box::new(else_value),
        })
    }

    fn logical_or(&mut self) -> Result<ConditionExpr, EvalError> {
        let mut left = self.logical_and()?;
        while self.eat(CppTokenKind::LogicalOr) {
            let right = self.logical_and()?;
            left = binary(BinaryOp::LogicalOr, left, right);
        }
        Ok(left)
    }

    fn logical_and(&mut self) -> Result<ConditionExpr, EvalError> {
        let mut left = self.bit_or()?;
        while self.eat(CppTokenKind::LogicalAnd) {
            let right = self.bit_or()?;
            left = binary(BinaryOp::LogicalAnd, left, right);
        }
        Ok(left)
    }

    fn bit_or(&mut self) -> Result<ConditionExpr, EvalError> {
        let mut left = self.bit_xor()?;
        while self.eat(CppTokenKind::Pipe) {
            let right = self.bit_xor()?;
            left = binary(BinaryOp::BitOr, left, right);
        }
        Ok(left)
    }

    fn bit_xor(&mut self) -> Result<ConditionExpr, EvalError> {
        let mut left = self.bit_and()?;
        while self.eat(CppTokenKind::Caret) {
            let right = self.bit_and()?;
            left = binary(BinaryOp::BitXor, left, right);
        }
        Ok(left)
    }

    fn bit_and(&mut self) -> Result<ConditionExpr, EvalError> {
        let mut left = self.equality()?;
        while self.eat(CppTokenKind::Ampersand) {
            let right = self.equality()?;
            left = binary(BinaryOp::BitAnd, left, right);
        }
        Ok(left)
    }

    fn equality(&mut self) -> Result<ConditionExpr, EvalError> {
        let mut left = self.relational()?;
        loop {
            let op = match self.kind() {
                Some(CppTokenKind::Equal) => BinaryOp::Equal,
                Some(CppTokenKind::NotEqual) => BinaryOp::NotEqual,
                _ => break,
            };
            self.index += 1;
            let right = self.relational()?;
            left = binary(op, left, right);
        }
        Ok(left)
    }

    fn relational(&mut self) -> Result<ConditionExpr, EvalError> {
        let mut left = self.shift()?;
        loop {
            let (kind, spans) = self.operator();
            let op = match kind {
                Some(CppTokenKind::Less) => BinaryOp::Less,
                Some(CppTokenKind::LessEqual) => BinaryOp::LessEqual,
                Some(CppTokenKind::Greater) => BinaryOp::Greater,
                Some(CppTokenKind::GreaterEqual) => BinaryOp::GreaterEqual,
                _ => break,
            };
            self.index += spans;
            let right = self.shift()?;
            left = binary(op, left, right);
        }
        Ok(left)
    }

    fn shift(&mut self) -> Result<ConditionExpr, EvalError> {
        let mut left = self.additive()?;
        loop {
            let (kind, spans) = self.operator();
            let op = match kind {
                Some(CppTokenKind::LeftShift) => BinaryOp::ShiftLeft,
                Some(CppTokenKind::RightShift) => BinaryOp::ShiftRight,
                _ => break,
            };
            self.index += spans;
            let right = self.additive()?;
            left = binary(op, left, right);
        }
        Ok(left)
    }

    fn additive(&mut self) -> Result<ConditionExpr, EvalError> {
        let mut left = self.multiplicative()?;
        loop {
            let op = match self.kind() {
                Some(CppTokenKind::Plus) => BinaryOp::Add,
                Some(CppTokenKind::Minus) => BinaryOp::Subtract,
                _ => break,
            };
            self.index += 1;
            let right = self.multiplicative()?;
            left = binary(op, left, right);
        }
        Ok(left)
    }

    fn multiplicative(&mut self) -> Result<ConditionExpr, EvalError> {
        let mut left = self.unary()?;
        loop {
            let op = match self.kind() {
                Some(CppTokenKind::Star) => BinaryOp::Multiply,
                Some(CppTokenKind::Slash) => BinaryOp::Divide,
                Some(CppTokenKind::Percent) => BinaryOp::Remainder,
                _ => break,
            };
            self.index += 1;
            let right = self.unary()?;
            left = binary(op, left, right);
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<ConditionExpr, EvalError> {
        let op = match self.kind() {
            Some(CppTokenKind::Plus) => Some(UnaryOp::Plus),
            Some(CppTokenKind::Minus) => Some(UnaryOp::Minus),
            Some(CppTokenKind::LogicalNot) => Some(UnaryOp::LogicalNot),
            Some(CppTokenKind::Tilde) => Some(UnaryOp::BitNot),
            _ => None,
        };

        if let Some(op) = op {
            self.index += 1;
            let operand = self.unary()?;
            return Ok(ConditionExpr::Unary {
                op,
                operand: Box::new(operand),
            });
        }

        self.primary()
    }

    fn primary(&mut self) -> Result<ConditionExpr, EvalError> {
        let Some(token) = self.peek() else {
            return Err(EvalError::UnexpectedEnd);
        };

        match token.kind {
            CppTokenKind::IntegerLiteral
            | CppTokenKind::CharLiteral
            | CppTokenKind::BoolLiteral => {
                let token = self.bump().expect("checked");
                Ok(ConditionExpr::Number(
                    parse_integer(token.text()).unwrap_or(0),
                ))
            }
            CppTokenKind::UserDefinedLiteral => {
                let Some(value) = condition_integer_value(token) else {
                    return Err(EvalError::ExpectedOperand { found: token.kind });
                };
                self.index += 1;
                Ok(ConditionExpr::Number(value))
            }
            CppTokenKind::LeftParen => {
                self.index += 1;
                let inner = self.conditional()?;
                if !self.eat(CppTokenKind::RightParen) {
                    return Err(EvalError::UnclosedParenthesis);
                }
                Ok(ConditionExpr::Group(Box::new(inner)))
            }
            CppTokenKind::Identifier => {
                // `defined` is an operator only here, and its operand is never expanded.
                if token.text() == "defined" {
                    return self.defined();
                }
                // **Every other builtin operator takes a parenthesised operand that is not an expression.**
                // `__has_include(<vector>)` cannot be read by the condition grammar — `<vector>` is not tokens it can
                // parse — so the operand is taken **verbatim**, spelling and all, and the evaluator asks the table
                // about it. That is also why `expand_condition` leaves these operands alone: expanding `__has_builtin`
                // 's argument would answer about a macro instead of about a name the compiler knows.
                if is_a_builtin_operator(token.text()) {
                    let name = token.text.clone();
                    // An operator with no readable operand — `__has_include` with nothing after it, a file being
                    // typed — cannot be read as an expression at all, which is what `ExpectedOperand` says.
                    let Some(operand) = self.parenthesised_spelling() else {
                        return Err(EvalError::ExpectedOperand {
                            found: self.kind().unwrap_or(CppTokenKind::Eof),
                        });
                    };
                    return Ok(ConditionExpr::Builtin {
                        name: name.as_str().into(),
                        operand,
                    });
                }
                let token = self.bump().expect("checked");
                Ok(ConditionExpr::Identifier(token.text.as_str().into()))
            }
            // `true` and `false` are not keywords in a conditional expression: they are identifiers,
            // and evaluate to `0` unless a macro gives them a value. The lexer produces them as
            // literals, so they are routed back to the identifier case.
            CppTokenKind::TrueKeyword | CppTokenKind::FalseKeyword => {
                let token = self.bump().expect("checked");
                Ok(ConditionExpr::Identifier(token.text.as_str().into()))
            }
            found => Err(EvalError::ExpectedOperand { found }),
        }
    }

    /// **The spelling between the parentheses**, with the parentheses consumed and the trivia dropped.
    ///
    /// What a builtin operator's operand is: `__has_include(<vector>)` arrives as `<`, `vector`, `>`, and the answer
    /// has to be about the file name `<vector>` — so the tokens' own spellings are joined **without separators**,
    /// which is what turns three tokens back into the one name. Whitespace inside is dropped for the same reason:
    /// `__has_include ( < vector > )` names the same file as `__has_include(<vector>)`, and a search that looked for
    /// `< vector >` would report it missing.
    ///
    /// `None` when there is no parenthesised operand at all — `__has_include` with nothing after it is a file being
    /// typed, and the caller turns that into [`Value::Unknown`] rather than into `false`.
    fn parenthesised_spelling(&mut self) -> Option<Box<str>> {
        // The operator itself is the token at the cursor; the operand follows it.
        self.index += 1;
        if !self.eat(CppTokenKind::LeftParen) {
            return None;
        }

        let mut spelling = String::new();
        let mut depth = 1isize;
        while let Some(token) = self.bump() {
            match token.kind {
                CppTokenKind::LeftParen => {
                    depth += 1;
                    spelling.push('(');
                }
                CppTokenKind::RightParen => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                    spelling.push(')');
                }
                kind if is_trivia(kind) => {}
                _ => spelling.push_str(token.text()),
            }
        }

        // An unterminated operand: mid-edit, and not an answer.
        (depth == 0).then(|| spelling.into_boxed_str())
    }

    /// `defined X` or `defined(X)`.
    fn defined(&mut self) -> Result<ConditionExpr, EvalError> {
        self.index += 1; // `defined`

        let parenthesised = self.eat(CppTokenKind::LeftParen);

        let Some(token) = self.peek() else {
            return Err(EvalError::ExpectedDefinedName);
        };
        if !token.is_identifier() && !is_keyword(token.kind) {
            return Err(EvalError::ExpectedDefinedName);
        }
        let name = self.bump().expect("checked").text.clone();

        if parenthesised && !self.eat(CppTokenKind::RightParen) {
            return Err(EvalError::UnclosedParenthesis);
        }

        Ok(ConditionExpr::Defined(name.as_str().into()))
    }
}

fn binary(op: BinaryOp, left: ConditionExpr, right: ConditionExpr) -> ConditionExpr {
    ConditionExpr::Binary {
        op,
        left: Box::new(left),
        right: Box::new(right),
    }
}

/// A condition's extent in the file, for diagnostics.
pub fn condition_range(tokens: &[Token]) -> Option<SourceRange> {
    let first = tokens.first()?;
    let last = tokens.last()?;
    Some(SourceRange::new(
        first.range.start_offset,
        last.range.end_offset() - first.range.start_offset,
    ))
}

#[cfg(test)]
mod tests {
    use super::parse_integer;

    #[test]
    fn parses_standard_and_microsoft_integer_suffixes() {
        for (text, expected) in [
            ("42", 42),
            ("42U", 42),
            ("42LL", 42),
            ("127i8", 127),
            ("32767i16", 32767),
            ("2147483647i32", 2147483647),
            ("9223372036854775807i64", 9223372036854775807),
            ("255ui8", 255),
            ("65535ui16", 65535),
            ("4294967295ui32", 4294967295),
            ("18446744073709551615ui64", 18446744073709551615),
            ("0xffffffffffffffffui64", 18446744073709551615),
        ] {
            assert_eq!(parse_integer(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn leaves_other_user_defined_suffixes_unreadable() {
        for text in ["42ms", "42_i64", "42i128", "42.0i64"] {
            assert_eq!(parse_integer(text), None, "{text}");
        }
    }
}
