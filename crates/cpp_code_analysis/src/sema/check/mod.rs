//! **Semantic checks**: what the analysis can say about a file that is *wrong*, as opposed to what it read.
//!
//! [`crate::FileDiagnostics::errors`] is the parser's answer — the text does not parse — and
//! [`crate::FileDiagnostics::notes`] is what the analysis knows but is not a complaint. This is the third thing a
//! diagnostics channel needs: a construct the grammar accepts and the language does not.
//!
//! # The shape of a check
//!
//! One rule, one file, and one `impl`:
//!
//! ```ignore
//! pub struct Unused;
//!
//! impl Check for Unused {
//!     const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::Unused];
//!
//!     fn check(context: &mut CheckContext<'_>) {
//!         // … and `context.add(code, range, name, message)` is how a finding is reported
//!     }
//! }
//! ```
//!
//! The file's name is the snake-case spelling of the code it reports — `unused.rs` reports `unused`,
//! `param_type_check.rs` reports `param-type-check` — so `grep unused` finds the rule, its tests and its
//! documentation in one pass. [`DiagnosticCode`] is the enum those codes come from, and its `name` is the only
//! place the kebab spelling is written.
//!
//! The shape follows `emmylua_code_analysis`'s `check/checker`: a [`Check`] trait carrying the codes it may report,
//! a [`CheckContext`] that collects findings and filters them through a [`CheckConfig`], and a `run` that is a flat
//! list of typed calls.
//!
//! # A decision comes from the tree; text is for messages
//!
//! The crate has a **lossless tree** and a **lexer**, and every question a check asks has a node or a token for its
//! answer: an access label is a `PublicAccess` node beside a `ClassBody`, a `class` is a `ClassKeyword` token on a
//! `ClassDef`, a declarator is a `Declarator` node, a condition is a `ParenExpr` node. Reaching past those for the
//! text is how this layer produced its first user-visible false positive: `assignment_in_condition` looked for the
//! first `(` and its match **in the text** of an `if`, counted a `<` in `i + 1 < argc` as an opening bracket, ran on
//! into the body, found an `=` in the first statement there, and reported *`=` in a condition is almost always a
//! `==`* on a line whose condition is two comparisons.
//!
//! So:
//!
//! ```text
//!   to decide    walk nodes (`children`, `descendants`) and tokens (`descendants_with_tokens`)
//!   to say       text: the message, and `source[range]` to quote what the reader wrote
//! ```
//!
//! A text comparison is allowed where the token **is** the answer - a keyword token compared against `"class"` has
//! the lexer's boundary around it, which is the whole difference from a substring search. Where a check still reads
//! text, the reason belongs in a comment beside it, and the honest reasons are narrow: a question about *layout*
//! (a directive's own line), or a conservative approximation of a control-flow question that a tree walk over one
//! file cannot answer.
//! # Why `run` is a list of `run_check::<T>` and not a list of closures
//!
//! It was the other shape — `timed(0, &|| …)`, `timed(1, &|| …)` — and the index was the defect: a check's name
//! lived in a second table (`crate::stages`), keyed by the same numbers, so adding a rule meant editing two lists
//! and keeping them in step by hand, with nothing checking that they were. The type carries the name now, the
//! table is gone, and a check that is not in `run` does not exist rather than silently never running.
//!
//! # No timer
//!
//! **The checks are not timed.** They were — a guard per check, with a stage name — and the instrumentation was
//! removed because it does not fit what it measures: diagnostics run on **every keystroke**, so a timer here is a
//! lock, an allocation and a line of output per check per keystroke, paid by every user to answer a question one
//! developer asks once. When the cost of this layer needs measuring, the measurement is a probe
//! (`examples/checks_timing.rs`), which can afford to be intrusive because it runs when somebody asks it to.
//!
//! # The contract: `Known::Yes` or `Known::No`, and nothing else
//!
//! **A check reports only what it knows.** [`Known`](crate::Known) has three values and this layer has two:
//!
//! ```text
//! Known::Yes(_)   the question was answered, and the answer is a problem      -> report
//! Known::No       the question was asked and the answer is a definite no      -> report, for a "not found"
//! Known::Unknown  the question was not answered, for a stated reason          -> report NOTHING
//! ```
//!
//! The third is not a gap in this layer, it is the design of the layer underneath it.
//! [`sema::resolve`](crate::sema::resolve) keeps the two "no"s apart on purpose: `Known::No` means a name is
//! **nowhere**, and [`UnknownReason::NotDeclaredHere`](crate::UnknownReason::NotDeclaredHere) means it is
//! *somewhere else* — usually a header the analysis has not read. The first is a fact about the file; the second
//! is a fact about us.
//!
//! # Why a check that reports nothing is the ordinary case, and why that is the point
//!
//! The failure mode this layer has to avoid is not missing a problem, it is **inventing one**, because an editor
//! that underlines correct code is one the user turns off — and then it reports nothing at all, forever. The
//! measurement that keeps it honest is a corpus that is *known good*: the standard library. A check that reports
//! anything at all on a header it read correctly is wrong, and that is a test that can fail.

use crate::DeclFact;
use crate::ImportOutcome;
use crate::ImportTarget;
use crate::IncludeForm;
use crate::Known;
use crate::ScopeTree;
use crate::file;
use crate::index;
use crate::index::types::ComputedType;
use crate::sema;
use cpp_parser::CppAstNode;
use cpp_parser::CppAttributeList;
use cpp_parser::CppCallExpr;
use cpp_parser::CppClassDef;
use cpp_parser::CppDeclaration;
use cpp_parser::CppDeclarator;
use cpp_parser::CppExpr;
use cpp_parser::CppLambdaExpr;
use cpp_parser::CppLiteralExpr;
use cpp_parser::CppParamList;
use cpp_parser::CppParenExpr;
use cpp_parser::CppParseError;
use cpp_parser::CppReturnStat;
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppSyntaxNode;
use cpp_parser::CppSyntaxToken;
use cpp_parser::CppTemplateParamList;
use cpp_parser::CppTokenData;
use cpp_parser::CppTokenKind;
use cpp_parser::CppTranslationUnit;
use cpp_parser::LexerConfig;
use cpp_parser::features;
use cpp_parser::is_trivia;
use cpp_parser::lex;
use cpp_parser::source_range;
use cpp_parser::subtree_text_spaced;
use cpp_parser::typed_descendants;
use std::path::Path;

use cpp_parser::SourceRange;

use crate::file::view::FileView;
use crate::{FileSummary, ProjectIndex};

pub mod abstract_class_instantiated;
pub mod access_invisible;
pub mod argument_count;
pub mod ascend_kernel;
pub mod assign_type_check;
pub mod assignment_in_condition;
pub mod bitfield_width;
// pub mod assign_type_check;
pub mod config;
pub mod diagnostic_code;
// **Being ported to the Check trait**: git mv'd to their new names, still written against the old
// Checks/Finding { check: … } shape, so they are declared again the moment their bodies are rewritten. Kept in
// the tree rather than deleted, because their reasoning (and the measured 119-findings defect they record) is what
// the ported versions have to preserve.
mod borrowed;
mod braces_around_statements;
pub mod concept_not_satisfied;
pub mod contract_placement;
mod cstyle_cast;
mod dangling_field;
mod dangling_return;
pub mod deref_type_check;
mod else_after_return;
pub mod final_hierarchy;
pub mod final_misplaced;
mod implicit_bool_conversion;
mod include_cleaner;
pub mod include_not_found;
pub mod keyword_macro;
mod macro_parentheses;
pub mod macro_redefined;
mod missing_include;
pub mod missing_return;
pub mod module_semantics;
pub mod override_nonexistent;
pub mod param_type_check;
pub mod pure_virtual_not_overridden;
pub mod redefinition;
pub mod return_type_mismatch;
mod simplify_boolean_expr;
pub mod syntax_error;
mod ue_generate_body;
mod ue_generated_header;
mod ue_macro_scope;
mod ue_naming;
mod ue_specifier;
pub mod undefined_field;
pub mod undefined_name;
pub mod unnecessary_branch;
mod unreal;
pub mod unresolved_type;
pub mod unused;
mod use_after_free;
mod use_auto;
mod use_nullptr;
mod use_override;

pub use config::CheckConfig;
pub use diagnostic_code::{DiagnosticCode, RuleSeverity, RuleTag};

/// **The checks' behaviour, one diagnostic per test file** — see [`test`].
#[cfg(test)]
mod test;

/// **What a check found**, in the form a diagnostics channel shows it.
///
/// A `Finding` is a *claim about a place in a file*, so it carries the span, the code and the sentence together: a
/// consumer that had to assemble the message from the parts would be a second author of it, and the two would
/// drift. The check that knows why it fired is the one that says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// The span to underline — the whole construct, not just its first token.
    pub range: SourceRange,
    /// The name the finding is about, as the file spells it. Empty when the finding is not about one name.
    pub name: String,
    /// **Which rule reported it** — the enum, not a string: see [`DiagnosticCode`].
    pub code: DiagnosticCode,
    /// The sentence shown to the user. Written by the check, because the check is what knows.
    pub message: String,
    /// **The compact recipe a code action turns into an edit**, when the rule knows a safe one.
    pub fix: Option<FixData>,
}

/// **The compact recipe a finding carries for its repair** — no context, no tree, just what the fix needs.
///
/// A check builds this while it already has the evidence (the name range, the type range, the function body). A code
/// action turns the recipe into text from the current file, so it neither rebuilds the check context nor walks the
/// tree per finding. The payload is deliberately the *smallest* fact each rule needs, not a serialised edit.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "fix", rename_all = "kebab-case")]
pub enum FixData {
    UseNullptr {
        start: usize,
        end: usize,
    },
    UseOverride {
        at: usize,
    },
    UseAuto {
        start: usize,
        end: usize,
    },
    Braces {
        start: usize,
        end: usize,
    },
    SimplifyIf {
        start: usize,
        end: usize,
    },
    SimplifyTernary {
        start: usize,
        end: usize,
    },
    ElseAfterReturn {
        remove_start: usize,
        block_start: usize,
        indent: String,
    },
    Unused {
        start: usize,
        end: usize,
    },
    MissingReturn {
        at: usize,
        indent: String,
        value: ReturnValue,
        inline: bool,
    },
    CStyleCast {
        start: usize,
        end: usize,
        type_start: usize,
        type_end: usize,
        operand_start: usize,
        operand_end: usize,
        /// **The cast removes `const`**, so the named cast is `const_cast`, not `static_cast`.
        const_cast: bool,
    },
    ImplicitBool {
        start: usize,
        end: usize,
    },
    RemoveInclude {
        start: usize,
        end: usize,
    },
}

/// **The value `missing-return` inserts**, limited to types whose default is known to be valid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReturnValue {
    Zero,
    False,
    Nullptr,
}

impl ReturnValue {
    pub fn text(self) -> &'static str {
        match self {
            ReturnValue::Zero => "0",
            ReturnValue::False => "false",
            ReturnValue::Nullptr => "nullptr",
        }
    }
}

impl FixData {
    /// Which rule owns this recipe.
    pub fn code(&self) -> DiagnosticCode {
        match self {
            FixData::UseNullptr { .. } => DiagnosticCode::UseNullptr,
            FixData::UseOverride { .. } => DiagnosticCode::UseOverride,
            FixData::UseAuto { .. } => DiagnosticCode::UseAuto,
            FixData::Braces { .. } => DiagnosticCode::BracesAroundStatements,
            FixData::SimplifyIf { .. } | FixData::SimplifyTernary { .. } => {
                DiagnosticCode::SimplifyBooleanExpr
            }
            FixData::ElseAfterReturn { .. } => DiagnosticCode::ElseAfterReturn,
            FixData::Unused { .. } => DiagnosticCode::Unused,
            FixData::MissingReturn { .. } => DiagnosticCode::MissingReturn,
            FixData::CStyleCast { .. } => DiagnosticCode::CStyleCast,
            FixData::ImplicitBool { .. } => DiagnosticCode::ImplicitBoolConversion,
            FixData::RemoveInclude { .. } => DiagnosticCode::UnusedInclude,
        }
    }
}

/// **One replacement in the file's own coordinates** — the unit a code action is made of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FixEdit {
    /// The span to replace, in the file's coordinates (not the rendering's).
    pub range: SourceRange,
    /// The text to put there.
    pub new_text: String,
}

impl FixEdit {
    pub fn new(range: SourceRange, new_text: impl Into<String>) -> Self {
        FixEdit {
            range,
            new_text: new_text.into(),
        }
    }

    /// An insertion at one point, as a zero-length replacement.
    pub fn insert(at: usize, new_text: impl Into<String>) -> Self {
        FixEdit::new(SourceRange::new(at, 0), new_text)
    }
}

/// **A repair a finding offers** — a title a client shows and the edits it applies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    pub title: String,
    pub edits: Vec<FixEdit>,
    /// May the client apply this without asking? A rule sets it only when it is sure the edit preserves meaning.
    pub preferred: bool,
}

impl Fix {
    pub fn quick(title: impl Into<String>, edits: Vec<FixEdit>) -> Self {
        Fix {
            title: title.into(),
            edits,
            preferred: true,
        }
    }

    pub fn cautious(title: impl Into<String>, edits: Vec<FixEdit>) -> Self {
        Fix {
            title: title.into(),
            edits,
            preferred: false,
        }
    }
}

/// **A check**: one rule, and the codes it may report.
///
/// `CODES` is what makes a whole check skippable: [`run_check`] does not call one whose every code is off, which is
/// the only skip that saves the walk rather than the message.
pub trait Check {
    /// The codes this check can report — see [`CheckConfig::is_enabled`].
    const CODES: &'static [DiagnosticCode];

    /// **The rule.** Report through [`CheckContext::add`], which is also where a disabled code is dropped.
    fn check(context: &mut CheckContext<'_>);

    /// **Turn this rule's recipe into an edit**, using the file text a code action already holds.
    ///
    /// No context, no tree, no diagnostics: the recipe was built while the rule had the evidence, and this only
    /// slices the current text. `None` covers a stale recipe (the text no longer has the expected shape).
    fn fix(_written: &str, _data: &FixData) -> Option<Fix> {
        None
    }
}

/// **Run one check, unless every code it reports is turned off.**
///
/// The skip is here rather than inside each check because the expensive part of a check is the walk over the tree,
/// not the sentence it produces: a rule the user turned off should cost nothing at all.
pub fn run_check<T: Check>(context: &mut CheckContext<'_>) {
    // **A C++-only rule costs nothing in a C file.** The filter below is the same answer one level up: a check whose
    // every code is C++-only is not a question about this file at all, so it is skipped before it walks the tree. A
    // check that reports both kinds still runs, and the per-finding filter drops the half that does not apply.
    if context.is_c() && T::CODES.iter().all(|code| code.is_cpp_only()) {
        return;
    }
    // **An Unreal rule costs nothing outside Unreal.** The project says whether it is engine code — see
    // `[unreal] enable` — and a rule that does not know is skipped before it walks anything.
    if !context.unreal && T::CODES.iter().all(|code| code.is_unreal_only()) {
        return;
    }
    // **An Ascend C rule costs nothing outside Ascend C.** The family replaces Unreal's boolean here because it is
    // the grammar and the project rules the restrictions belong to; a CUDA or plain C++ file is skipped before the
    // tree walk.
    if !context.ascend_c && T::CODES.iter().all(|code| code.is_ascend_only()) {
        return;
    }
    if T::CODES.iter().any(|code| context.config.is_enabled(*code)) {
        // **Which rule costs what**, at `CPPLS_TRACE_DIAGNOSTICS=1`. A pull on the reader'"'"'s project takes seconds to
        // answer zero findings, and the table is the only way to say which rule spends them rather than guess.
        T::check(context);
    }
}

/// **Turn a finding's recipe into an edit** — the code-action half of a check.
///
/// No context and no tree: the recipe already has the ranges the rule needed, and every implementation slices the
/// text it is given. A stale recipe returns `None`; see [`Check::fix`].
pub fn fix(written: &str, data: &FixData) -> Option<Fix> {
    match data {
        FixData::UseNullptr { .. } => use_nullptr::UseNullptr::fix(written, data),
        FixData::UseOverride { .. } => use_override::UseOverride::fix(written, data),
        FixData::UseAuto { .. } => use_auto::UseAuto::fix(written, data),
        FixData::Braces { .. } => {
            braces_around_statements::BracesAroundStatements::fix(written, data)
        }
        FixData::SimplifyIf { .. } | FixData::SimplifyTernary { .. } => {
            simplify_boolean_expr::SimplifyBooleanExpr::fix(written, data)
        }
        FixData::ElseAfterReturn { .. } => else_after_return::ElseAfterReturn::fix(written, data),
        FixData::Unused { .. } => unused::Unused::fix(written, data),
        FixData::MissingReturn { .. } => missing_return::MissingReturn::fix(written, data),
        FixData::CStyleCast { .. } => cstyle_cast::CStyleCast::fix(written, data),
        FixData::ImplicitBool { .. } => {
            implicit_bool_conversion::ImplicitBoolConversion::fix(written, data)
        }
        FixData::RemoveInclude { .. } => include_cleaner::IncludeCleaner::fix(written, data),
    }
}

/// **Everything a check is given, and where it puts what it found.**
///
/// Deliberately *not* a [`Session`](crate::Session). A check that could ask the session anything would eventually
/// ask it to parse something, and a diagnostics channel whose cost is "one parse per check per keystroke" is a
/// channel that gets removed. What is here is a view of **one file** and the index as it stands.
/// **One unresolved module import as the scanner answered it** — see [`CheckContext::module_imports`].
#[derive(Debug, Clone)]
pub struct ModuleImportResolution {
    pub target: ImportTarget,
    pub outcome: ImportOutcome,
    pub range: SourceRange,
}

pub struct CheckContext<'a> {
    /// The file being checked, as the index spells it — the key to every answer below.
    pub path: &'a Path,
    /// The file's summary: the facts its own text produced. A check that needs only this is a check that cannot be
    /// wrong about another file.
    pub summary: &'a FileSummary,
    /// **The declarations the cooked reading gives this file**, when one exists.
    ///
    /// A macro-declared type is in this reading and not in the summary: `typedef kvec_t(Object) Array;` is a
    /// `typedef` of a macro invocation, so the file's own text has no `Array` fact. Checks that read type spellings
    /// use [`CheckContext::declarations`] and therefore see the type the compiler saw.
    pub cooked: Option<&'a [DeclFact]>,
    /// **The file's questions, and the only way a check asks them.**
    pub model: sema::model::SemanticModel<'a>,
    /// **The text a range from the *tree* is an offset into** — the view's own reading, which is the **rendering**:
    /// macros expanded, directives resolved, headers inlined where their `#include` was.
    ///
    /// Settled by reading [`Session::view`](crate::Session::view) rather than by experiment, after a test of mine
    /// concluded the opposite from a fixture whose include had silently failed: its first line is *"The rendering, or
    /// a request for it — **never the file's own tokens**"*. A rendering is a unit walk, a preprocess and a render —
    /// 65–190 ms for a standard-library header, and megabytes of text — which is why it is built on request and why
    /// [`CheckContext::own_syntax_nodes`] prunes what it produces.
    ///
    /// So this text is **not** the file the reader is looking at; that one is [`CheckContext::written`].
    pub source: &'a str,
    /// **The text a range from the *summary* is an offset into** — the file as the reader wrote it.
    ///
    /// Two texts, because this layer reads ranges from two places and they are in two coordinate systems:
    ///
    /// ```text
    ///   a range from `context.tree()`     -> context.source    the rendering
    ///   a range from `context.summary`    -> context.written   the file
    /// ```
    ///
    /// Measured, and it is what this field was added for: `macro_redefined` compared two `#define` bodies through
    /// the *rendering* while the ranges came from the summary — so it read a fragment of the expanded function
    /// against nothing at all, and reported a macro as a redefinition of itself.
    ///
    /// What a finding is *published in* is the file's coordinates, because the server places a range with the VFS
    /// line index. That crossing belongs where a finding is added — see [`CheckContext::add`].
    pub written: &'a str,
    /// **The parse errors of the reading this run is about**, which is what the `syntax-error` check publishes.
    ///
    /// Passed in rather than asked for: the errors belong to the **tree**, and this context deliberately holds a
    /// *model* over it — a check that could reach the tree would be a check that could re-parse.
    pub errors: &'a [CppParseError],
    /// **The view this run is about**, which is what turns a range from the tree into a range in the file.
    ///
    /// Held for that one crossing and nothing else: a check that reached through it could parse, which is the
    /// thing [`CheckContext`]'s own documentation says this layer must not be able to do.
    pub view: &'a FileView,
    /// **The regions the cook decided not to compile**, in the file's own coordinates.
    ///
    /// A finding whose range starts inside one of these is about text the program does not contain: an `#include`
    /// in an `#ifdef HAVE_ACL` branch a Windows build never enters, a declaration behind `#if 0`. The checks read
    /// the file's **own** summary, which keeps every branch, so the guard a fact records is only one way to decide
    /// this — and the one that cannot answer when the macro walk does not know the name. The cook already answered:
    /// its inactive regions are what it did not put in the rendering, and this is the same answer applied to every
    /// finding rather than to `include-not-found` alone.
    pub inactive: &'a [SourceRange],
    /// Which codes may be reported — see [`CheckConfig`].
    pub config: CheckConfig,
    /// **Run the conservative Include Cleaner?** — `[diagnostics] include_cleaner`.
    pub include_cleaner: bool,
    /// **The language this file is compiled as** — `-std=c++17`, `-std=gnu89`, or "not told".
    ///
    /// A rule is not always a rule in both languages: a C program has no `static_cast`, so a C-style cast is the only cast
    /// there is and [the rule that flags one](super::cstyle_cast) must not fire. `family()` answers `None` when the
    /// configuration enables both families, which is the honest answer for a parse nobody configured.
    pub language: features::LanguageConfig,
    /// **Is this project Unreal Engine code?** — the switch that makes the two engine rules run, and the reason they
    /// are not on for an ordinary C++ project: `class Widget` would be reported as a missing `A`/`U`/`F` prefix.
    pub unreal: bool,
    /// **Is this file in the Ascend C family?** — the switch the AI Core restriction rules turn on.
    pub ascend_c: bool,
    /// **The file whose includes decide visibility.** It is the checked file for a source; for a header with a chosen
    /// compilation it is **the unit that includes it**, because a name may come from the includer's earlier headers
    /// and is not in the header's own include closure.
    pub visible_from: &'a Path,
    /// **The directories whose files this project may add an `#include` for** — the workspace root, and (once libraries
    /// exist) each library's own path.
    ///
    /// A check that proposes an edit *into another file's existence* must know which files are the project's: a
    /// toolchain header, a module unit read for `import std;` and a vendored tree outside the workspace are all in the
    /// index, and none of them may be suggested — see [`super::missing_include`].
    pub inside: &'a [std::path::PathBuf],
    /// **What the session's module scanner resolved for this file's imports**, when the session supplied it.
    ///
    /// A module import can fail in ways the file's summary cannot describe — the conventional file exists but
    /// declares another module, or only an implementation unit, or the header of a header unit was not found. The
    /// scan happens once in the session so that a rule reading it does no I/O and asks one component rather than
    /// reimplementing the resolver. Empty for a context built by hand, where no scan is available.
    pub module_imports: &'a [ModuleImportResolution],
    findings: std::cell::RefCell<Vec<Finding>>,
    /// **Every node of this file's own text, walked once.**
    ///
    /// Each rule asks [`CheckContext::own_syntax_nodes`] for its own node kind, and the walk behind that answer is
    /// the same walk for every rule — so a pass over a 2 701-line file walked the tree twenty-five times, once per
    /// rule. It is a `OnceCell` rather than a field filled in `new` because many of the rules in one pass are
    /// skipped entirely (a C-only project, a code the reader turned off): the walk is paid by the first rule that
    /// needs it, and no rule pays twice.
    nodes: std::cell::OnceCell<Vec<CppSyntaxNode>>,
    /// **The file's own function definitions**, walked and classified once — three rules ask for them, each with its
    /// own walk over every declaration in the file. See `CheckContext::functions`.
    functions: std::cell::OnceCell<Vec<CppSyntaxNode>>,
}

/// **Which reading a check is asking for.**
///
/// The two readings are not interchangeable: a macro definition or an `#include` edge is only in the written text, while
/// a type declared by a macro (`typedef kvec_t(Object) Array;`) is only in the cooked reading. A check states its source
/// rather than reaching into `summary.declarations` and getting whichever reading happens to exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeclarationSource {
    /// Facts about the file's own text.
    Raw,
    /// The best declaration list available: cooked when present, otherwise raw. A caller that can tolerate the weaker
    /// reading for a non-type question uses this; a caller that needs the compiler's reading uses [`Self::Required`].
    Cooked,
    /// The cooked declarations, or no answer. A check that reads a type must use this rather than silently fall back.
    Required,
}

impl<'a> CheckContext<'a> {
    /// A context for one file — the session builds these; a test builds one to ask about a fixture.
    pub fn new(
        path: &'a Path,
        summary: &'a FileSummary,
        cooked: Option<&'a [DeclFact]>,
        model: sema::model::SemanticModel<'a>,
        source: &'a str,
        written: &'a str,
        errors: &'a [CppParseError],
        view: &'a FileView,
        inactive: &'a [SourceRange],
        config: CheckConfig,
        include_cleaner: bool,
        language: features::LanguageConfig,
        unreal: bool,
        ascend_c: bool,
        inside: &'a [std::path::PathBuf],
        visible_from: &'a Path,
    ) -> Self {
        CheckContext {
            path,
            summary,
            cooked,
            model,
            source,
            written,
            errors,
            view,
            inactive,
            config,
            include_cleaner,
            language,
            unreal,
            ascend_c,
            inside,
            visible_from,
            module_imports: &[],
            findings: std::cell::RefCell::new(Vec::new()),
            nodes: std::cell::OnceCell::new(),
            functions: std::cell::OnceCell::new(),
        }
    }

    /// **The declarations a rule asks for** — see [`DeclarationSource`].
    ///
    /// `Required` is the no-fallback form: a check that reads a type must use it, because the raw summary has no fact
    /// for `typedef kvec_t(Object) Array;`. `Cooked` is for a non-type question that can still answer from the written
    /// text when no cooking exists. Neither is a silent fallback: the source is named at the call site.
    pub fn declarations(&self, source: DeclarationSource) -> Option<&[DeclFact]> {
        match source {
            DeclarationSource::Raw => Some(&self.summary.declarations),
            DeclarationSource::Cooked => Some(self.cooked.unwrap_or(&self.summary.declarations)),
            DeclarationSource::Required => self.cooked,
        }
    }

    /// **Report a finding whose range is in the *tree*.**
    ///
    /// The ordinary entry point, because most checks read the tree — and the range they have is therefore in the
    /// **rendering**, which is not the text a client is showing. The crossing happens here: see
    /// [`CheckContext::in_the_file`], and use [`CheckContext::add_in_the_file`] for a finding whose range already
    /// came from the summary.
    ///
    /// A check says what it found and does not ask whether anyone wants to hear it: the filter belongs here because
    /// there are eleven checks and the twelfth would forget. This is also where a per-line suppression will go (a
    /// comment naming a code on the line the finding is on), for the same reason — one place, so that no check has
    /// to know it was suppressed.
    /// **Is this offset inside a branch the cook did not compile?** — the same question [`CheckContext::push`] asks
    /// of a finding`s range before it drops it, exposed for a rule that has to *compare* two facts and must not
    /// count one that is not in force.
    pub fn a_dead_branch_holds(&self, offset: usize) -> bool {
        self.inactive
            .iter()
            .any(|span| span.start_offset <= offset && offset < span.end_offset())
    }
    pub fn add(
        &self,
        code: DiagnosticCode,
        range: SourceRange,
        name: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.add_with_fix_data(code, range, name, message, None);
    }

    /// [`CheckContext::add`], with the compact recipe a code action turns into an edit.
    pub fn add_with_fix(
        &self,
        code: DiagnosticCode,
        range: SourceRange,
        name: impl Into<String>,
        message: impl Into<String>,
        fix: FixData,
    ) {
        self.add_with_fix_data(code, range, name, message, Some(fix));
    }

    fn add_with_fix_data(
        &self,
        code: DiagnosticCode,
        range: SourceRange,
        name: impl Into<String>,
        message: impl Into<String>,
        fix: Option<FixData>,
    ) {
        let in_the_reading = range;
        let range = self.in_the_file(range);
        self.push(code, range, Some(in_the_reading), name, message, fix);
    }

    /// **Report a finding whose range is already in the file** — for the checks that read the *summary*, whose
    /// every range is a file offset (see [`CheckContext::written`]).
    ///
    /// A second method rather than a flag, because the difference is which text the range came from and a check
    /// that got it wrong would put a squiggle on another line rather than fail to compile.
    pub fn add_in_the_file(
        &self,
        code: DiagnosticCode,
        range: SourceRange,
        name: impl Into<String>,
        message: impl Into<String>,
    ) {
        self.add_in_the_file_with_fix_data(code, range, name, message, None);
    }

    /// [`CheckContext::add_in_the_file`], with a repair recipe.
    pub fn add_in_the_file_with_fix(
        &self,
        code: DiagnosticCode,
        range: SourceRange,
        name: impl Into<String>,
        message: impl Into<String>,
        fix: FixData,
    ) {
        self.add_in_the_file_with_fix_data(code, range, name, message, Some(fix));
    }

    fn add_in_the_file_with_fix_data(
        &self,
        code: DiagnosticCode,
        range: SourceRange,
        name: impl Into<String>,
        message: impl Into<String>,
        fix: Option<FixData>,
    ) {
        self.push(code, range, None, name, message, fix);
    }

    /// **A range read from the tree, said in the file's coordinates** — the crossing a fix method needs.
    pub fn file_range(&self, range: SourceRange) -> SourceRange {
        self.in_the_file(range)
    }

    /// **A node's text, as a slice of the rendering** — no `SyntaxText`, no `String`, no `trim`.
    ///
    /// `node.text()` builds a `SyntaxText` and `.to_string()` copies it; a check that asks for the text of hundreds of nodes
    /// per file pays that copy for each. The source the node's range came from is right here, so the answer is a slice.
    ///
    /// **No `trim`.** A *token* never carries surrounding whitespace, and a node from this tree carries only what the cook
    /// put between its tokens — which is the text a reader wrote, not padding a caller has to strip. The first version of
    /// these checks trimmed anyway, which was a habit from reading file text rather than a need.
    pub fn node_text(&self, node: &CppSyntaxNode) -> &'a str {
        let range = source_range(node.text_range());
        self.source
            .get(range.start_offset..range.end_offset())
            .unwrap_or_default()
    }

    /// **What the reader wrote for this node**, in the file's own coordinates — the counterpart of
    /// [`CheckContext::node_text`] for a rule that judges a *spelling*.
    ///
    /// `node_text` slices [`CheckContext::source`], which is the **rendering**: macros expanded and the tokens spaced
    /// by the renderer's own rule (a space only where leaving it out would change a token). A rule that looks for
    /// `"== true"` in that text is therefore depending on the renderer's spacing, which is not a fact about the
    /// reader's code — and when the renderer stopped writing that space, nlohmann/json's `simplify-boolean-expr`
    /// went silent and its test failed with "the file produced []". Mapping the range back through the view answers
    /// the file's text instead.
    ///
    /// `None` when the node's text is not written in this file (it came out of another file's macro body) — the
    /// caller then decides, and `node_text` is the honest fallback.
    pub fn node_written_text(&self, node: &CppSyntaxNode) -> Option<&'a str> {
        let range = source_range(node.text_range());
        let start = self
            .view
            .file_offset_of(file::coordinates::ReadingOffset::new(range.start_offset))?;
        let end = self
            .view
            .file_offset_of_end(file::coordinates::ReadingOffset::new(range.end_offset()))?;
        self.written.get(start.get()..end.get())
    }

    /// **Is this file compiled as C?** — the question a rule that only makes sense for C++ asks before it fires.
    ///
    /// `None` (a configuration that enables both families) answers `false`: a rule is quiet when it *knows* the language is
    /// C, not when it cannot tell, so an unconfigured project keeps the findings it had.
    pub fn is_c(&self) -> bool {
        self.language.family() == Some(features::Family::C)
    }

    /// **Is this a string literal in a `char *` position, in C?** — the one conversion C answers differently.
    ///
    /// In C a string literal's type is `char[N]` — **no `const`** (C11 6.4.5p6: "the multibyte character sequence is
    /// then used to initialize an array of static storage duration and length just sufficient to contain the
    /// sequence"). So `char *p = "…";` is an exact conversion there, where in C++ it is a discarded qualifier. The
    /// type layer spells a literal `const char*` in **both** languages, because a spelling is one answer for two; the
    /// language is known here and the expression is in hand, so the rules can say what C says.
    ///
    /// Only a **literal** expression counts: a `const char *` *variable* dropped into a `char *` is a
    /// discarded qualifier in C too, and the compilers warn about it (`-Wdiscarded-qualifiers`).
    ///
    /// The target is asked **structurally** — [`is_a_char_pointer`] reads the type's own variants, so `char const *`
    /// and `const char*` are one question and no spelling is scanned. Measured on redis 8.x: eleven
    /// `assign-type-check`, eight `return-type-mismatch` and one `param-type-check` finding, every one of them this
    /// pair — `char *cset = "…";` is how that code was written (`docs/c-support.md` §8).
    pub fn a_string_literal_in_a_char_pointer_position(
        &self,
        expression: &CppSyntaxNode,
        target: &ComputedType,
    ) -> bool {
        self.is_c() && is_a_string_literal(expression) && is_a_char_pointer(target)
    }
    /// **The comment and literal ranges of the file as written**, for the rules that read the *text* rather than the tree.
    ///
    /// A rule that scans `written` — `cstyle_cast`, `use_auto` — is scanning prose and data as well as code, and the
    /// spellings it looks for occur in both: a comment that says "we removed `(int)` casts" and a string that contains
    /// `"NULL"` are not a cast and a null pointer. The reading has this for free (the cook strips comments), the written
    /// text does not, so the check layer lexes once and hands the ranges over.
    ///
    /// **One lex per call**, not per offset: the two rules that need it call this once and test every candidate against the
    /// list. A lex is not a parse — it is the `skip_trivia` the parser already does — and two per file per run is not the
    /// cost this layer is written against.
    pub fn comments_and_literals(&self) -> Vec<SourceRange> {
        let (tokens, _) = lex(self.written, &LexerConfig::default());
        tokens
            .into_iter()
            .filter(|token| {
                matches!(
                    token.kind,
                    CppTokenKind::LineComment
                        | CppTokenKind::BlockComment
                        | CppTokenKind::StringLiteral
                        | CppTokenKind::CharLiteral
                )
            })
            .map(|token| token.range)
            .collect()
    }

    /// Is this file offset inside a comment or a literal?
    pub fn in_a_comment_or_literal(&self, offset: usize, protected: &[SourceRange]) -> bool {
        protected
            .iter()
            .any(|range| offset >= range.start_offset && offset < range.end_offset())
    }

    /// **A range read from the tree, said in the file's coordinates.**
    ///
    /// The outbound half of the crossing this crate makes everywhere else: a range in the rendering is an offset
    /// into text the cook produced — macros expanded, a header inlined, a directive resolved away — and a client is
    /// showing the **file**. `file_offset_of` maps both ends, and a token a macro produced reports *where the macro
    /// was invoked*, which is the place the reader can see.
    ///
    /// An end that cannot be placed keeps the start, so a half-mappable range is a short one rather than a lost
    /// finding; a **start** that cannot be placed leaves the range alone, which is the only honest thing left to do
    /// and is also what the checks did before this crossing existed. Measured before it did: on a file with a
    /// header inlined, `unused`'s finding for a local after the `#include` was published **on the line the header
    /// occupied** — the same offset in a shorter text.
    fn in_the_file(&self, range: SourceRange) -> SourceRange {
        let Some(start) = self
            .view
            .file_offset_of(file::coordinates::ReadingOffset::new(range.start_offset))
        else {
            return range;
        };
        // **The end is a different question from the start** - see `FileView::file_offset_of_end`: asking
        // `file_offset_of` about an end that falls in whitespace walks forward to the next token, which is how a
        // finding about the value `123` came out covering the rest of the line. Measured on the user's own code:
        // `std::string x = 123;` underlined from `123` to the end of the statement.
        let end = self
            .view
            .file_offset_of_end(file::coordinates::ReadingOffset::new(range.end_offset()))
            .unwrap_or(start);
        SourceRange::new(start.get(), end.get().saturating_sub(start.get()))
    }

    /// **The summary fact for a name this file's own tree writes** — the answer a check needs when it has the
    /// function's *node* and wants what the fact layer recorded (its return `DeclaredType`, its parameters).
    ///
    /// The name's range is mapped into the file's own coordinates first ([`CheckContext::in_the_file`]), because the
    /// tree the checks walk is the rendering, where a macro expansion shifts every offset after it. A function whose
    /// name a macro produced has no fact of its own, and answers `None` — the caller says nothing rather than
    /// guessing at a declaration it does not have.
    pub fn fact_declared_at(&self, name_range: SourceRange) -> Option<&DeclFact> {
        let in_the_file = self.in_the_file(name_range);
        self.summary.declarations.iter().find(|fact| {
            fact.name_range.start_offset == in_the_file.start_offset
                && fact.name_range.end_offset() == in_the_file.end_offset()
        })
    }

    /// The one place a finding becomes a [`Finding`] — see [`CheckContext::add`].
    fn push(
        &self,
        code: DiagnosticCode,
        range: SourceRange,
        in_the_reading: Option<SourceRange>,
        name: impl Into<String>,
        message: impl Into<String>,
        fix: Option<FixData>,
    ) {
        if !self.config.is_enabled(code) {
            return;
        }

        // **A finding in a branch nobody compiles is not a finding about the program.** The checks read the file's
        // own summary, which keeps every branch; the cook is the reading that decided which of them exist, and its
        // inactive spans are in this same coordinate system. Filtered here rather than in each rule so that a new
        // check cannot forget it — measured on neovim's `os/fs.c`, whose `<sys/acl.h>` is written inside
        // `#ifdef HAVE_ACL` and was reported although the cooked rendering has no such include.
        if self.inactive.iter().any(|span| {
            span.start_offset <= range.start_offset && range.start_offset < span.end_offset()
        }) {
            return;
        }

        // **"Nothing declares it" is a claim about a reading, and a reading with a header missing is not one.**
        // `include-not-found` already reports the absent header; the names that would have come from it are absent for
        // that reason, and reporting both is one fact told twice — the second time as a defect in the reader's code.
        // Measured on sqlite: 593 `unresolved-call-or-receiver` findings, every one a name from a header the tree does
        // not contain. A *macro* include is not this case: its target is unknown until the macro is expanded, which is
        // why the rule does not report those either.
        if code.claims_a_name_is_absent()
            && self
                .summary
                .includes
                .iter()
                .any(|include| include.resolved.is_none() && include.form != IncludeForm::Macro)
        {
            return;
        }

        // **A C++-only rule says nothing about a C file** — see [`DiagnosticCode::is_cpp_only`]. The skip in
        // [`run_check`] covers a check that is entirely C++, and this covers the codes of a check that reports both.
        if self.is_c() && code.is_cpp_only() {
            return;
        }

        // **A finding has to be about this file's own text.** A rendering has a header inlined where its `#include`
        // was, so a node a check finds may belong to **another file** — and its range, mapped back through the span
        // table, lands on the `#include` line. That is the coordinate defect a reader sees as a diagnostic drawn
        // over the wrong line, and the cook already answers the question per token: `RenderedSpan::written` is `None`
        // exactly where the text came from somewhere else. Asking it here is the same lesson as the AST layer — the
        // machinery existed, and this layer was re-deriving a worse version of it by comparing texts.
        if let Some(in_the_reading) = in_the_reading
            && !self.view.was_written_here(in_the_reading)
        {
            return;
        }
        self.findings.borrow_mut().push(Finding {
            range,
            name: name.into(),
            code,
            message: message.into(),
            fix,
        });
    }

    /// **The file's tree** — through the model, which is the only place it lives.
    pub fn tree(&self) -> &CppSyntaxNode {
        self.model.tree()
    }

    /// **The scopes of the file's own text**, which is what turns a name in an expression into a declaration.
    pub fn scopes(&self) -> &ScopeTree {
        self.model.scopes()
    }

    /// The index as it stands. Answers about *other* files are answers about whatever was indexed — which is why a
    /// check may only report a definite `Known::No`, and never an absence of an answer.
    pub fn index(&self) -> &ProjectIndex {
        self.model.index()
    }

    /// **The typed root of this file's tree** — where every check should start.
    ///
    /// The crate has a typed AST (`CppTranslationUnit`, `CppIfStat`, `CppClassDef`, `CppParamList`, …) and this
    /// layer was written without it: every check compared `CppSyntaxKind`s and re-implemented, by hand, the
    /// accessors the typed layer already has. The cost is not only verbosity - a hand-written kind comparison is a
    /// decision made by the check about a shape the parser owns, and when the shape moves the check goes quiet
    /// (measured twice: `int f() { }` is not a `FunctionDef`, and `struct` is a `StructDef` rather than a
    /// `ClassDef`) instead of failing to compile.
    ///
    /// The cast is cheap - the rowan node is handed back, not rebuilt - and `None` only for a tree that is not a
    /// translation unit, which is a state this analysis cannot be handed.
    pub fn root(&self) -> Option<CppTranslationUnit> {
        // The trait has to be in scope for `cast`, which is where the typed layer puts it.
        CppTranslationUnit::cast(self.tree().clone())
    }
    /// **The type of an expression** — the model's, remembered per node for as long as this request lasts.
    pub fn type_of(&self, expression: &CppSyntaxNode) -> Known<(ComputedType, std::path::PathBuf)> {
        self.model.type_of(expression)
    }

    /// **Every node of this file's own text** — the one traversal a check should walk.
    ///
    /// It exists because `self.tree().descendants()`, which is what every check in this layer used, is the wrong
    /// question twice over:
    ///
    /// ```text
    ///   the scope     the tree is a **rendering** — see `CheckContext::source` — so a full walk visits every node
    ///                 of every inlined header, and a node from another file is not a fact about this one. In a
    ///                 rendering the inlined text arrives as **top-level children** of the translation unit, and the
    ///                 cook marks exactly that per token (`RenderedSpan::written`), so pruning the children that were
    ///                 not written here removes a whole header for the cost of one question per child
    ///   the shape     a walk that compares `CppSyntaxKind` by hand is this layer guessing at a shape the parser owns
    ///                 — see `CheckContext::own`, which asks the typed layer instead
    /// ```
    ///
    /// Both are answered by the same observation: in a rendering, the text of an inlined header is spliced in where
    /// the directive was, so it arrives as **top-level children** of the translation unit. The cook marks exactly
    /// that per token (`RenderedSpan::written`), so pruning the children that were not written here removes the whole
    /// header at the cost of one question per child — and everything below a kept child is this file's own text.
    ///
    /// (A child that is only *partly* this file's — a declaration whose first tokens come from a macro defined
    /// elsewhere — is pruned whole, which is the safe direction: not reporting is a missed finding, reporting on
    /// another file's text is a wrong one. The direction is why [`CheckContext::own_tokens`] does its own filtering
    /// per token instead: a *count* of spellings may see the uses inside a pruned child without acting on its text.)
    /// **The top-level pieces of this file's own text** — what the two iterators below are built on.
    ///
    /// Kept separate because a token walk has to start here and not from every node: taking
    /// `descendants_with_tokens()` of each node of a tree yields every token once per ancestor, which inflated
    /// `unused`'s spelling counts until the rule never fired — measured, two of its tests went red.
    fn own_top_level_nodes(&self) -> Vec<CppSyntaxNode> {
        let root = self.tree().clone();
        let mut kept = Vec::new();
        for child in root.children() {
            let range = source_range(child.text_range());
            if self.view.was_written_here(range) {
                kept.push(child);
            }
        }
        kept
    }

    /// **Every node of this file's own text**, once each, in document order.
    /// **Every node of this file's own text**, once each, in document order.
    ///
    /// # The `once(child)` that made every declaration count twice
    ///
    /// This used to be `once(child.clone()).chain(child.descendants())`, and `descendants()` **already includes the
    /// node it is called on** — so every top-level child was yielded twice. Measured on `int unfinished() { }`, which
    /// holds one declaration: `own_syntax_nodes()` counted **9** where `descendants()` is 8, and the function
    /// definition list held the same `Declaration 0..20` at index 0 *and* index 1.
    ///
    /// What it cost depends on the check, which is why it went unnoticed. A check that filters for a **kind below** a
    /// declaration — every statement walk, every expression walk — never saw it, because a `Declaration` is not the
    /// thing it asks for. The two that ask about *declarations themselves* reported every finding **twice**:
    /// measured, `missing-return` gave two identical findings for `int unfinished() { }`. A duplicate that only
    /// surfaces on the one node type nothing else looks at.
    pub fn own_syntax_nodes(&self) -> impl Iterator<Item = CppSyntaxNode> + '_ {
        self.the_own_nodes().iter().cloned()
    }

    /// **This file's own function definitions**, classified once for the whole pass.
    ///
    /// Three rules want them — `argument-count`, `missing-return` and `unused` — and each used to filter every
    /// declaration in the file for the shape itself. The predicate is not free: it casts a node and inspects a
    /// declarator, and on a 2 701-line file the three walks were most of what those rules cost before doing any work
    /// of their own.
    pub fn functions(&self) -> &[CppSyntaxNode] {
        self.functions.get_or_init(|| {
            // **Declarations first, then the shape question.** Only a `Declaration` can define a function, and asking
            // the predicate of every node in the file — names, literals, specifiers — is what this walk did: the
            // predicate casts to a declaration and returns `false` for all of them.
            self.own::<CppDeclaration>()
                .map(|declaration| declaration.syntax().clone())
                .filter(is_a_function_definition)
                .collect()
        })
    }

    /// The walk behind [CheckContext::own_syntax_nodes], done once for the whole pass.
    fn the_own_nodes(&self) -> &[CppSyntaxNode] {
        self.nodes.get_or_init(|| {
            self.own_top_level_nodes()
                .into_iter()
                .flat_map(|child| child.descendants())
                .collect()
        })
    }

    /// **Every node of this file's own text, of one type** — what a check actually asks for.
    ///
    /// ```ignore
    ///   for statement in context.own::<CppIfStat>() { … }         // not: filter(|node| CppSyntaxKind::from(…))
    /// ```
    ///
    /// The typed layer is what makes this possible: `CppAstNode::cast` is the parser's own answer to "is this node
    /// that", and a check that asks it cannot be wrong about a shape the parser owns. The hand-written kind
    /// comparisons this replaces went quiet twice — a definition is not a `FunctionDef`, and `struct` is a
    /// `StructDef` — while compiling and looking correct.
    pub fn own<T: CppAstNode + 'static>(&self) -> impl Iterator<Item = T> + '_ {
        self.own_syntax_nodes().filter_map(T::cast)
    }

    /// **Every member access in this file's own text** — `a.b`, `a->b`, by the definition the sema layer owns.
    ///
    /// The definition is [`crate::sema::resolve::member_access_of`] and not a node kind, because the two disagree
    /// and the sema layer is the one that is right: measured with `cpp_dump`, `w.secret` parses as
    ///
    /// ```text
    ///   Syntax(IndexExpr)
    ///     Syntax(IdentifierExpr) "w"    Token(Dot) "."    Token(Identifier) "secret"
    /// ```
    ///
    /// — an **`IndexExpr`**, exactly as `arr[0]` is, which is what `member_access_of` says in its own documentation
    /// (*"`arr[0]` is the same node kind with brackets instead of a dot"*). The typed layer's `CppMemberExpr` accepts
    /// `MemberExpr | ArrowExpr`, kinds this grammar does not appear to produce for a dot, so a check filtering on it
    /// finds **nothing at all** — measured: `access_invisible` counted 38 own nodes and **0** member expressions, and
    /// `undefined-field` has been blind to `.` for as long as it has existed.
    ///
    /// The kinds are still used as a cheap filter before the shape is read, so the cost is one kind test per node
    /// rather than a child list per node — `CppIndexExpr`/`CppMemberExpr` would be two casts per node, and this is
    /// the hot path of four checks.
    pub fn member_accesses(&self) -> Vec<(CppSyntaxNode, sema::resolve::MemberAccess)> {
        self.own_syntax_nodes()
            .filter(|node| {
                matches!(
                    // **The kind here is a filter over *shapes*, not a claim about what a node means** — the claim
                    // is `member_access_of`'s, and it reads the operator to make it. That distinction is what makes
                    // this use legitimate: `.` arrives as `IndexExpr`, which the typed layer would call an index.
                    CppSyntaxKind::from(node.kind()),
                    CppSyntaxKind::IndexExpr | CppSyntaxKind::MemberExpr | CppSyntaxKind::ArrowExpr
                )
            })
            .filter_map(|node| sema::resolve::member_access_of(&node).map(|access| (node, access)))
            .collect()
    }

    /// **Every token of this file's own text, once each** — for the checks that count spellings rather than read
    /// structure.
    ///
    /// The filtering is **per token and over the whole tree**, not through [`CheckContext::own_top_level_nodes`],
    /// and that is a measured correction: a top-level declaration is pruned whole when *any* token in it was not
    /// written here, and almost every real function body calls a header's macro (`cast_sizet`, `luaL_checkany`, an
    /// `assert`). Measured on Lua 5.5.0's `lbaselib.c`, **4** of ~50 top-level declarations survived that pruning,
    /// this walk counted **41** tokens for a 20 KB file, and `unused` reported `res` as "declared here and never
    /// used" although the file writes it three times — the first use being `checkvalres(res)`, a macro invocation
    /// whose argument the pruning had dropped with its declaration. A token-level question has a token-level answer:
    /// a token came from this file exactly when its `written` span exists.
    pub fn own_tokens(&self) -> impl Iterator<Item = CppTokenData> + '_ {
        let root = self.tree().clone();
        root.children()
            .flat_map(|child| child.descendants_with_tokens().collect::<Vec<_>>())
            .filter_map(|element| element.into_token())
            .filter(|token| self.view.was_written_here(source_range(token.text_range())))
            .map(|token| CppTokenData {
                kind: token.kind().into(),
                range: source_range(token.text_range()),
            })
    }

    /// Take the findings, sorted the way a list reads — see [`run`].
    fn into_findings(self) -> Vec<Finding> {
        // **Sorted by position**, because the order the checks happen to be listed in is an implementation detail
        // and a diagnostics list sorted by it is a list that reshuffles when a check is added. Two findings at the
        // same offset keep the order they were produced in, which is the order of `run` — deliberate, so that the
        // more specific check is written first and reads first.
        let mut findings = self.findings.into_inner();
        findings.sort_by_key(|finding| (finding.range.start_offset, finding.range.length));
        findings
    }
}

// **Every function *definition* in this file** - a node with both a parameter list and a body.
//
// Recognised by **shape** rather than by node kind, and that is not tidiness: measured, `int count() { }` at file
// scope is **not** a `FunctionDef` in this grammar - the dump shows a `NameExpr`, a `ParameterList` and a
// `CompoundStat` with no function node around them - so every check that filtered on that kind reported nothing,
// on every file, while looking correct. A definition is what has a parameter list and a body; which node the
// grammar wrapped them in is its business.

/// **The condition of an `if`/`while`/`switch`, taken from the node and never from its text.**
///
/// A node's child is what the parser decided the condition is. This was a text scan in two checks at once - the
/// first `(` and its match - and counting parentheses through text means deciding what a `<` is, which is how a
/// condition holding `i + 1 < argc` was read past its own `)` and into the body.
pub fn condition_of(statement: &CppSyntaxNode) -> Option<CppSyntaxNode> {
    // **The typed layer's node for a parenthesised condition**, rather than "the first child that is not the body":
    // `CppParenExpr` is the parser's own answer, and `a < b` inside it cannot be mistaken for a bracket.
    CppParenExpr::cast(statement.clone())
        .is_some()
        .then(|| statement.clone())
        .or_else(|| {
            statement
                .children()
                .find_map(|child| CppParenExpr::cast(child).map(|p| p.syntax().clone()))
        })
}

/// **The one word a condition is, when it is a bare literal** — `true`, `false`.
///
/// Decided from the **tokens**, through the typed layer's own vocabulary: the parentheses and the whitespace are
/// dropped by kind, and what is left has to be exactly one token that is the keyword. A string literal is a
/// different kind, so `if ("true")` cannot be read as the keyword.
///
/// The kind comes out as `CppTokenKind::from(CppKind::from(token.kind()))`, and the shape of that expression is the
/// point: this crate's rowan kind is [`CppKind`], the wrapper around `Node(CppSyntaxKind)` and `Token(CppTokenKind)`,
/// so a token's kind is only usable once unwrapped. `examples/token_kinds.rs` prints both halves for any source,
/// which is how a round spent believing the wrong thing about this API was settled.
pub fn literal_condition_of(condition: &CppSyntaxNode) -> Option<String> {
    let mut words = Vec::new();
    for token in condition
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
    {
        match CppTokenKind::from(token.kind()) {
            CppTokenKind::LeftParen
            | CppTokenKind::RightParen
            | CppTokenKind::Whitespace
            | CppTokenKind::Newline => {}
            CppTokenKind::TrueKeyword => words.push("true".to_string()),
            CppTokenKind::FalseKeyword => words.push("false".to_string()),
            // Anything else — a name, a literal, an operator — means the condition is not a bare literal.
            _ => return None,
        }
    }

    match words.as_slice() {
        [word] => Some(word.clone()),
        _ => None,
    }
}
/// **Is this node a class-like *definition*?** — `class`, `struct` or `union`.
///
/// Delegated to the typed layer, which already answers exactly this: `CppClassDef::can_cast` accepts `ClassDef`,
/// `StructDef` **and** `UnionDef`, and it carries `get_name_text`, `is_struct` and `is_union` with it.
///
/// This function used to compare `CppSyntaxKind::ClassDef` by hand, which is the defect the whole round is about: it
/// worked on every `class` and on **no `struct` at all** — and `struct` is what `std::string` and the user's own
/// types are. Measured with `cpp_dump`: `struct MyString { … }` is a **`StructDef`**. The typed layer had known that
/// all along; this layer was re-deriving a worse answer from a node kind.
pub fn is_a_class_definition(node: &CppSyntaxNode) -> bool {
    CppClassDef::cast(node.clone()).is_some()
}

/// **Is this node a function definition?** See [`function_definitions`] for why the question is about shape.
pub fn is_a_function_definition(node: &CppSyntaxNode) -> bool {
    use cpp_parser::{CppAstNode, CppCompoundStat, CppDeclaration};

    // **The body is a direct child and the parameters are not**, which is the asymmetry that made this predicate
    // wrong the first time and silent for three checks: measured, `int count() { }` is a `Declaration` whose
    // `CompoundStat` is a child while its `ParameterList` is a grandchild, inside `InitDeclarator > Declarator`. The
    // predicate is now written with the typed layer, where that asymmetry is the difference between `children` and
    // `descendants` rather than a fact a reader has to remember.
    let Some(declaration) = CppDeclaration::cast(node.clone()) else {
        return false;
    };
    let Some(body) = declaration.children::<CppCompoundStat>().next() else {
        return false;
    };
    let body = span_of(body.syntax());

    // **The parameters must belong to THIS declaration's declarator, not to anything inside it.**
    //
    // The version before asked only whether *some* parameter list in this node began before the body — and a class
    // definition satisfies that: measured, `struct S { ~S() {} };` is a `Declaration` whose `DeclSpecifierSeq` holds
    // the `StructDef`, so its `CompoundStat` child is **the class body** and a method's parameter list begins before
    // it. Every class with a defined member was therefore a "function definition", and the checks that ask this
    // question reported the class itself. Measured through `ctor_probe`: `struct S { ~S() {} };` at namespace scope
    // came out as a definition whose return type was the whole `struct S { … }` text.
    //
    // Anchoring on the declaration's **own** `InitDeclarator` is what makes the parameters the ones the body belongs
    // to. A definition has exactly one: `int f() { }` and `S::S() { }` each put their `()` inside it.
    let Some(parameters) =
        function_parameters(declaration.syntax()).map(|parameters| span_of(parameters.syntax()))
    else {
        return false;
    };

    // The list is inside the head, so it starts before the body; and the body is not inside the list, which is what
    // `void f(int g(void))` would otherwise look like — a list inside a list.
    !contains(parameters, body) && parameters.0 < body.0
}

/// **The parameter list a function declaration writes**, without walking its body.
///
/// `CppDeclaration::get_param_list` is the declarator's own list — a function's body belongs to the declaration, so
/// `descendants()` reached every lambda in it and answered *their* lists as well as this one's (measured: a function with a
/// lambda answered two parameters). The walk of the whole body was also the cost: three checks ask this per function.
///
/// A node that is not a declaration keeps the typed descendant walk, which is what a caller handing in a lambda's body needs.
fn function_parameters(function: &CppSyntaxNode) -> Option<CppParamList> {
    use cpp_parser::{CppAstNode, CppDeclaration, CppLambdaExpr, CppParamList};
    if let Some(declaration) = CppDeclaration::cast(function.clone()) {
        return declaration.get_param_list();
    }
    if let Some(lambda) = CppLambdaExpr::cast(function.clone()) {
        return lambda.get_params();
    }
    typed_descendants::<CppParamList>(function).next()
}

/// **The `return`s a function's body holds**, without the ones a nested lambda owns.
///
/// A closure's result type is deduced from its own `return`s, so a rule judging *this* function's return type must not read them —
/// and `descendants()` has no way to skip a subtree. The walk stops at a `CppLambdaExpr`.
pub fn the_returns_in(function: &CppSyntaxNode) -> Vec<CppReturnStat> {
    let mut found = Vec::new();
    let body =
        CppDeclaration::cast(function.clone()).and_then(|declaration| declaration.get_body());
    if let Some(body) = body {
        collect_returns(body.syntax(), &mut found);
    }
    found
}

fn collect_returns(node: &CppSyntaxNode, found: &mut Vec<CppReturnStat>) {
    if let Some(returned) = CppReturnStat::cast(node.clone()) {
        found.push(returned);
        return;
    }
    for child in node.children() {
        if CppLambdaExpr::can_cast(child.kind().into()) {
            continue;
        }
        collect_returns(&child, found);
    }
}

/// A node's span as `(start, end)` offsets — what the rest of this layer compares, and cheap to pass around.
fn span_of(node: &CppSyntaxNode) -> (usize, usize) {
    let range = node.text_range();
    (usize::from(range.start()), usize::from(range.end()))
}

/// Does `outer` contain `inner`? Both are `(start, end)` in the same text's offsets.
fn contains(outer: (usize, usize), inner: (usize, usize)) -> bool {
    outer.0 <= inner.0 && outer.1 >= inner.1
}

/// **The body of a function definition**, when it has one.
///
/// Asked of the typed layer: a body is a `CppCompoundStat`, and where the parser put it is the parser's business —
/// which is the lesson of the two defects this layer has already had from hand-rolled shape tests.
pub fn body_of(function: &CppSyntaxNode) -> Option<CppSyntaxNode> {
    use cpp_parser::{CppAstNode, CppCompoundStat, CppDeclaration};
    CppDeclaration::cast(function.clone())?
        .children::<CppCompoundStat>()
        .next()
        .map(|body| body.syntax().clone())
}
/// **Every function *definition* in this file's own text.**
///
/// ```text
///   reported by  missing-return, param-type-check, return-type-mismatch
/// ```
///
/// It walks [`CheckContext::own_syntax_nodes`] — this file's own text, with the inlined headers pruned — and asks
/// [`is_a_function_definition`], which is the **one** place that question is answered.
///
/// It used to answer it here as well, with a second copy of the shape test that asked for the parameter list *and*
/// the body to be direct children. That copy was the broken one, the predicate beside it had already been fixed, and
/// the three checks that call this function therefore reported nothing on any file while looking correct — measured,
/// and the reason their positive tests were still ignored.
pub fn function_definitions(context: &CheckContext<'_>) -> Vec<CppSyntaxNode> {
    context.functions().to_vec()
}
/// **The return type a function definition writes**, as the text before its name.
///
/// Read as **text** rather than as nodes, because the recovery the grammar performs around a declarator is what
/// makes a node-shaped answer unreliable here: `int* f()`, `const std::string& f()` and `auto f()` each have to come
/// out as the spelling the reader wrote.
///
/// `None` for a definition with nothing before its name — a constructor — and for a head this cannot read.
/// **The specifier keywords that are not a return type.**
///
/// A declaration's specifier sequence holds the *declaration specifiers* — and several of them say how a function is
/// built rather than what it returns. `static int f()` puts `static` in that sequence, `constexpr ~S()` puts
/// `constexpr` there and **no type at all**, and both were being read out as the return type:
///
/// ```text
///   constexpr ~S() {}                return_type_written_by -> Some("constexpr")   should be None
///   static int f() {}                return_type_written_by -> Some("static int")  should be "int"
///   virtual int f() {}               return_type_written_by -> Some("virtual int") should be "int"
///   explicit S(int a) {}             return_type_written_by -> Some("explicit S")  should be None
/// ```
///
/// A list of spellings is the **weakest** form this rule can take, and it is chosen deliberately: the specifier
/// sequence is read as text (see [`return_type_written_by`] for why), and the alternative — a second reader of the
/// same sequence that decides by token kind — is the defect this whole function exists to remove. The list is
/// C++'s own set of decl-specifiers that cannot be part of a type, and a spelling that is missing from it shows up as
/// a wrong message rather than as a wrong finding, which is the direction to be wrong in.
const NOT_A_TYPE: &[&str] = &[
    "constexpr",
    "consteval",
    "constinit",
    "static",
    "inline",
    "virtual",
    "explicit",
    "friend",
    "extern",
    "mutable",
    "register",
    "thread_local",
    "typedef",
];

/// **The three parts of a function's head, read once**: what it returns, what it is called, and where that name is.
///
/// One function rather than three, because the three are answers about **one** span of text and three readers of it
/// disagreed — each in its own way, and each silently:
///
/// ```text
///   return_type_written_by read the whole head as the type   -> "explicit S", "int S::f", "static int"
///   name_declared_by       read the last child ending before
///                          the parameter list                 -> None for every definition
///   range_of_the_name      compared a node kind that does not exist -> None for every function
/// ```
///
/// Splitting the head once means a constructor cannot be given a return type by one reader while another reader
/// fails to see it is a constructor.
pub struct FunctionHead {
    /// What the definition writes before its name, with the specifiers above removed. `None` for a constructor, a
    /// destructor and an `operator` — the three shapes that write no return type.
    pub returns: Option<String>,
    /// The name as written: `f`, `~S`, `S`, `operator+`.
    pub name: String,
    /// Where that name is, for a diagnostic. The whole span for an `operator`, which is not one token.
    pub name_range: SourceRange,
}

/// **The return type a function definition writes**, as [`function_head`] reads it.
///
/// Kept as a named function because it is the question three checks ask; it is one line over the head reader so that
/// the type, the name and the name's range cannot come from three readers that disagree.
/// **A type fact`s qualified name, and its bases qualified the same way.**
///
/// A type fact records its **namespace** in `scope` (`Base` inside `namespace n` has `scope = "n"`) while its
/// members record the **qualified class** (`n::Base`). The rules that pair a class with its members compared the two
/// spellings, so inside a namespace nothing matched: `use-override`, `override-nonexistent` and `access-invisible`
/// were silent for every class in a namespace and worked at global scope. Measured on
/// `C:\Users\zc\Desktop\cpp_template` (`corpus/findings/members2.cpp`).
///
/// The bases need the same treatment for a second reason: `members_of` is keyed by the qualified name, and a base
/// written `Base` inside `n` is `n::Base`.
pub fn qualified_class_and_bases(fact: &DeclFact) -> (String, Vec<String>) {
    let space = fact.scope.as_deref();
    let class = match space {
        Some(space) => format!("{space}::{}", fact.name),
        None => fact.name.to_string(),
    };
    let bases = fact
        .bases()
        .iter()
        .map(|base| match space {
            Some(space) if !base.contains("::") => format!("{space}::{base}"),
            _ => base.to_string(),
        })
        .collect();
    (class, bases)
}

pub fn return_type_written_by(function: &CppSyntaxNode) -> Option<String> {
    function_head(function)?.returns
}

/// Read a function's head — see [`FunctionHead`].
pub fn function_head(function: &CppSyntaxNode) -> Option<FunctionHead> {
    // **Anchored on the parameter list**, found through the typed AST: a function's name is written immediately
    // before its `(`, in every spelling. `CppParamList::cast` rather than a kind comparison, because the node is
    // `ParameterList` — a kind this grammar does not have under that name, so a kind comparison matched nothing.
    let parameters = function_parameters(function)?;
    let open = usize::from(parameters.syntax().text_range().start());

    // **A function template`s head does not begin with its template parameters** — they are written before the return
    // type, and the definition node *wraps* the declaration that holds them: asking the node itself
    // (`CppDeclaration::cast(function)`) answered `None` for every function **definition** written
    // `template<…> auto f() -> T`, so the head came out as `template <class T> [[nodiscard]] auto` and
    // `return-type-mismatch` compared that spelling — silent for every function template. Measured on
    // `C:\Users\zc\Desktop\cpp_template` (`corpus/findings/templates.cpp`).
    //
    // The attribute list goes with it: `[[nodiscard]]` is not a type either, and the `NOT_A_TYPE` strip below works
    // on whole words, which `[[nodiscard]]` is not.
    let excluded: Vec<(usize, usize)> = [
        function
            .descendants()
            .find(|node| CppTemplateParamList::can_cast(node.kind().into()))
            .map(|node| span_of(&node)),
        function
            .descendants()
            .find(|node| CppAttributeList::can_cast(node.kind().into()))
            .map(|node| span_of(&node)),
    ]
    .into_iter()
    .flatten()
    .collect();
    // Every non-trivia token of the head, in order: everything before the `(`.
    let head: Vec<CppSyntaxToken> = function
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| usize::from(token.text_range().end()) <= open)
        .filter(|token| !is_trivia(CppTokenKind::from(token.kind())))
        .filter(|token| {
            let range = token.text_range();
            let (start, end) = (usize::from(range.start()), usize::from(range.end()));
            !excluded
                .iter()
                .any(|(head_start, head_end)| *head_start <= start && end <= *head_end)
        })
        .collect();

    // **The name.** An `operator` is spelled `operator` plus a symbol and is not an identifier at all; a destructor
    // is `~` plus the class name; everything else ends at its last identifier.
    // **The name, and where it starts — which is also where the return type ends.**
    //
    // An `operator` is spelled `operator` plus a symbol and is not an identifier at all; a destructor is `~` plus the
    // class name; everything else ends at its last identifier. In all three the name **begins** at the token this
    // finds, and the head the return type is read from is what comes before that.
    let (name, name_range, name_starts_at) =
        match head.iter().position(|token| token.text() == "operator") {
            Some(at) => {
                let last = head.last()?;
                (
                    head[at..]
                        .iter()
                        .map(|token| token.text().to_string())
                        .collect::<String>(),
                    source_range(head[at].text_range().cover(last.text_range())),
                    at,
                )
            }
            None => {
                let at = head
                    .iter()
                    .rposition(|token| token.kind() == CppTokenKind::Identifier.into())?;
                // A leading `~` belongs to the name: `~S` is a destructor, and a caller comparing the name with the
                // enclosing class has to see the same spelling the reader wrote.
                let start = if at > 0 && head[at - 1].text() == "~" {
                    at - 1
                } else {
                    at
                };
                (
                    head[start..=at]
                        .iter()
                        .map(|token| token.text().to_string())
                        .collect::<String>(),
                    source_range(head[start].text_range().cover(head[at].text_range())),
                    start,
                )
            }
        };
    let before_the_name = &head[..name_starts_at];

    // What is left before the name, minus the specifiers that are not a type.
    //
    // **Rebuilt from the tokens with the separation the SOURCE has, not the rendering.** The rendering collapses
    // whitespace, so its text for `int S::f() { }` is `int S::f() { }` — the type `int` and the *name's* scope `S::`
    // standing next to each other with nothing between them, which no reading of that text can tell apart. Measured,
    // every attempt to slice it gave `Some("int S::")`.
    //
    // The token stream keeps what the file wrote: `int` and `S` are two tokens with a space between them in the
    // source, and a `::` is a token of its own. Reading each token's own text and inserting the **source's** gap
    // between neighbours reconstructs the head as the reader wrote it, which is what a message has to show.
    let mut returns = String::new();
    let mut previous_end: Option<usize> = None;
    let own_text = function.text().to_string();
    let function_starts = usize::from(function.text_range().start());
    for token in before_the_name {
        let range = token.text_range();
        let (start, end) = (usize::from(range.start()), usize::from(range.end()));
        if let Some(previous_end) = previous_end {
            let gap = source_between(&own_text, function_starts, previous_end, start);
            returns.push_str(gap);
        }
        returns.push_str(token.text());
        previous_end = Some(end);
    }
    for specifier in NOT_A_TYPE {
        // Whole words only: `static_cast` is not a storage class, and neither is a type whose name contains one of
        // these spellings.
        returns = returns
            .split(' ')
            .filter(|word| word.trim() != *specifier)
            .collect::<Vec<_>>()
            .join(" ");
    }
    let returns = returns.trim().to_string();

    // **A qualified definition writes its scope, and the scope is not the type.** `int S::f()` writes `S::` in the
    // head between the return type and the name, and a reader that took "everything before the name" collected it:
    // measured, `Some("int S::")`.
    //
    // The head this reads **ends at the name**, so the scope of the declared name is simply a `::` that the head ends
    // with, and what precedes it is the type. What must not be cut is the scope *within* a type: `const std::string&
    // f()` puts `const std::string&` here, and it does not end with a `::` at all.
    //
    // This is the second judgement written for it. The first asked whether the text after the `::` started with the
    // name — which is empty here by construction, so it matched nothing and `int S::f()` kept its `S::`; the second
    // asked whether the text before it ended with the name, which compares the *scope's* name (`S`) against the
    // *function's* (`f`) and so also matched nothing. Both were answers to a question this reader had already
    // answered by cutting the name off.
    let returns = returns.trim().to_string();
    // **The head of a template is not part of its return type.** A function template`s declaration node begins at
    // `template`, and the node the checks are handed does not always hold the `TemplateParamList` as a child, so the
    // span exclusion above can miss: the spelling came out as `template <class T> [[nodiscard]] auto` — a wrong
    // message, and `return-type-mismatch` silent because it compares that spelling. Cutting the two shapes here is
    // text, and it is what makes both right. Measured on `C:\Users\zc\Desktop\cpp_template`.
    let returns = strip_leading_attributes(&strip_the_template_head(&returns));
    let returns = if returns.ends_with("::") {
        strip_trailing_scopes(&returns)
    } else {
        returns
    };
    // `int*` and `int *` are one type; the `*` run is kept as written, so `int *` is the spelling given back.
    let returns = returns.trim().to_string();

    // **A trailing return type is the return type, and it is written after the name.** `auto f() -> int` declares
    // `int`; a reader that stops at the name answers `auto`, and every consumer of this head treats `auto` as
    // "deduced, do not judge" — so `return "text";` inside such a function was silent while the same body under a
    // written prefix return type was reported. The trailing type wins whenever both are written: `auto` is a
    // placeholder rather than a type, and the arrow names the type it stands for.
    let returns = if returns == "auto" || returns == "decltype(auto)" {
        trailing_return_type_written_by(function).unwrap_or(returns)
    } else {
        returns
    };

    // **The three shapes C++ gives no return type to.** `~S` and `operator*` are spelled that way and no scope
    // table would name them; a constructor is an *ordinary identifier* whose name is the class's, which is why it
    // is the one case this cannot decide from the name alone and asks the enclosing class instead.
    let returns = if returns.is_empty()
        || name.starts_with('~')
        || name.starts_with("operator")
        || declares_the_enclosing_class_named(function, &name)
    {
        None
    } else {
        Some(returns)
    };

    Some(FunctionHead {
        returns,
        name,
        name_range,
    })
}

/// **The gap the source has between two offsets**, or a single space when it cannot be read.
///
/// Used by [`function_head`] to put the separation back between tokens: the rendering removes whitespace, so its text
/// has `int` and `S` adjacent where the file wrote a space, and `int S::f()` is unreadable from that text alone.
/// Plain bytes rather than a comment-aware scan, because what stands between two tokens of one function's head is
/// whitespace — anything else would be a token, and a token is one of the two ends.
/// **Drop a leading `template <…>` head** — `template <class T> auto f()` is `auto f()`.
///
/// Walks to the matching `>` so a head with a default argument or a nested template-id is cut whole.
fn strip_the_template_head(head: &str) -> String {
    let head = head.trim();
    let Some(rest) = head.strip_prefix("template") else {
        return head.to_string();
    };
    let rest = rest.trim_start();
    let mut depth = 0usize;
    for (at, character) in rest.char_indices() {
        match character {
            '<' => depth += 1,
            '>' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return rest[at + 1..].trim().to_string();
                }
            }
            _ => {}
        }
    }
    head.to_string()
}

/// **Drop the attribute lists a declaration may write before its type** — `[[nodiscard]] int f()` is `int f()`.
fn strip_leading_attributes(head: &str) -> String {
    let mut head = head.trim();
    while head.starts_with("[[") {
        let Some(end) = head.find("]]") else { break };
        head = head[end + 2..].trim();
    }
    head.to_string()
}

fn source_between(function_text: &str, function_starts: usize, from: usize, to: usize) -> &str {
    let (from, to) = (
        from.saturating_sub(function_starts),
        to.saturating_sub(function_starts),
    );
    function_text.get(from..to).unwrap_or(" ")
}

/// **The type written after `->`**, as the source spells it, or `None` for a function without one.
///
/// The wrapper node's own text starts at the `->`, so the text is read from the `TypeId` inside it — which is the
/// type itself, and the reason `get_trailing_return_type` returns that node rather than the wrapper.
fn trailing_return_type_written_by(function: &CppSyntaxNode) -> Option<String> {
    let declarator = function
        .descendants()
        .find(|node| CppDeclarator::can_cast(node.kind().into()))?;
    let written = CppDeclarator::cast(declarator)?.get_trailing_return_type()?;
    let text = subtree_text_spaced(written.syntax()).trim().to_string();
    (!text.is_empty()).then_some(text)
}

/// **Drop every scope name a head ends with** — `int a::b::` becomes `int`.
///
/// The head a definition writes ends at the name it declares, so a qualified definition leaves the scopes it reached
/// the name through: `int S::f()` reads as `int S::`, and `int a::b::c()` as `int a::b::`. Each `word::` at the end is
/// one of those scopes and none of them is a type.
///
/// A **loop** rather than one pass, because a namespace nests: measured, one pass left `int a:` from `int a::b::c()`
/// — the first scope went and the second stayed, and the answer named a type that does not exist.
fn strip_trailing_scopes(head: &str) -> String {
    let mut head = head.trim_end().to_string();
    while head.ends_with("::") {
        head.truncate(head.len() - 2);
        head = head.trim_end().to_string();
        // The scope's own name goes with it — the last identifier-shaped word, removed as a whole.
        //
        // Splitting on "not alphanumeric or `_`" is what went wrong twice here: measured, `int a::b::` left `int a:`
        // and then `int a`, because the split ran on the *colons* and on the space instead of on the word boundary.
        // The word is what has to go, so the boundary is what it is found by.
        let word_starts = head
            .rfind(|character: char| !(character.is_alphanumeric() || character == '_'))
            .map(|at| at + 1)
            .unwrap_or(0);
        head.truncate(word_starts);
        head = head.trim_end().to_string();
    }
    head
}

/// See [`missing_return::declares_the_enclosing_class`]'s rule, applied to a name that has already been read.
///
/// Here rather than in the caller because the head reader is what has the name and the node, and a second walk of
/// the ancestors from outside would be a second answer to the same question.
fn declares_the_enclosing_class_named(function: &CppSyntaxNode, name: &str) -> bool {
    use cpp_parser::{CppAstNode, CppClassDef, CppCompoundStat};

    // **The nearest class-like definition, by name**, and a body stops the walk: a class declared inside a function does not
    // enclose it. The name is the definition's own (`get_name_text`), not the last identifier written before its body.
    for ancestor in function.ancestors().skip(1) {
        if CppCompoundStat::can_cast(ancestor.kind().into()) {
            return false;
        }
        if let Some(class) = CppClassDef::cast(ancestor.clone()) {
            return class
                .get_name_text()
                .is_some_and(|declared| declared == name.trim_start_matches('~'));
        }
    }
    false
}
/// **The last identifier written inside a node** — the name a call would spell, the name a declaration declares.
///
/// Shared by the two checks that pair a call with a declaration, because both need the same answer to "which name
/// is this": the *last* one written, so that a return type (`int scale(…)`), a scope (`w.scale(…)`) and a template
/// head (`vector<int>::push_back(…)`) all end at the name and not at something before it.
pub fn spelling_of(node: &CppSyntaxNode) -> Option<String> {
    node.descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| token.kind() == CppTokenKind::Identifier.into())
        .last()
        .map(|token| token.text().to_string())
}

/// **The name a call is to** — `f` for `f(x)`, `push_back` for `v.push_back(x)`, `free` for `ns::free(p)`.
///
/// Asked of the callee's **expression**, not of the last identifier written inside it: `(*p)(x)` is a call through a pointer,
/// and the last identifier in it is `p` — a name the call does not name, which a token walk would look up as a function.
pub fn callee_name_of(callee: &CppExpr) -> Option<String> {
    let token = match callee {
        CppExpr::NameExpr(name) => name.get_last_name_token(),
        CppExpr::IndexExpr(index) => index.get_member_name(),
        CppExpr::MemberExpr(member) => member.get_member_name(),
        // A parenthesised, dereferenced or cast callee is not a name the caller wrote.
        _ => None,
    }?;
    Some(token.get_name_text().to_string())
}

/// **The name token a declaration or definition writes** — the last non-trivia token before its parameter list.
///
/// This is the one place that answers *where the name is*, and everything that needs the name comes through it:
/// [`name_declared_by`] takes its text and a diagnostic takes its range. One question, one implementation — the
/// alternative is what this replaced, which was two readers of the same fact that disagreed.
///
/// # Why the parameter list is the anchor
///
/// Because a function's name is written immediately before its `(`, in every spelling this layer sees: `int f()`,
/// `void C::f()`, `Name::~Name()`, `operator int()`, `int (S::*p)()`. A reader that anchored on anything else had to
/// decide which of the tokens before the list is *the* name, and both earlier attempts got that wrong in a different
/// way:
///
/// ```text
///   "the last child ending before the parameter list starts"
///       `take_while` stops at the FIRST child that ends after it — and the first child of
///       `int unfinished() { }` is `DeclSpecifierSeq \"int \"`, which does not. So the head was
///       empty and name_declared_by answered None for every definition. Measured.
///   "the first identifier spelled like the name"
///       matched the return type, and produced a range from `int` to the end of the file. Measured.
/// ```
///
/// The list is found through the **typed** AST ([`CppParamList`](cpp_parser::CppParamList)) rather than by comparing
/// node kinds: the kind is `ParameterList`, a kind this grammar does not have under that name, so a kind comparison
/// silently matched nothing — which is the trap the `cast` rule exists for.
///
/// The **token** is returned rather than its text, because the two callers want different halves of it and both are
/// cheaper from here: [`name_declared_by`] takes the spelling, and a diagnostic takes the range.
pub fn name_token_of(function: &CppSyntaxNode) -> Option<CppSyntaxToken> {
    let parameters = function_parameters(function)?;
    let open = usize::from(parameters.syntax().text_range().start());

    function
        .descendants_with_tokens()
        .filter_map(|element| element.into_token())
        .filter(|token| usize::from(token.text_range().end()) <= open)
        .filter(|token| !is_trivia(CppTokenKind::from(token.kind())))
        .filter(|token| token.kind() == CppTokenKind::Identifier.into())
        .last()
}

/// **The name a function declares** — see [`function_head`], which reads it together with the return type and
/// therefore cannot disagree with it about which name it found.
pub fn name_declared_by(function: &CppSyntaxNode) -> Option<String> {
    Some(function_head(function)?.name)
}

/// **Can a value of this type build an object of that class?** — asked of the **index**, never of a tree.
///
/// ```text
///   Some(true)    a constructor could take it: the class has a constructor whose parameter could accept this type
///   Some(false)   nothing in the class can: it has constructors and none of them could, or it has none at all
///   None          not this layer's question: the class is not in the index, or a parameter is written in a way
///                 that decides nothing (`_Ty`, a template parameter, a type from a header nobody indexed)
/// ```
///
/// # Why the facts and not the tree
///
/// `CppMember` carries the class's own [`DeclFact`], and a function's `DeclFact::parameter_list` is **the parameter
/// list as its file spells it** — stored, in the index's own words, *"because a query holds one file and the
/// parameters are written in another… re-parsing that header per member query is the cost this field exists to
/// avoid"*. That is exactly this question: `std::string x = 123;` is asked from a `.cpp` whose `<string>` is not its
/// own text, and the answer is a fact about `<string>` that the index already holds.
///
/// A check that instead walked the **rendering** for the class would be doing the work this field exists to prevent
/// — and would find nothing at all when the class comes from a header, which is the case that matters.
///
/// # The rule, and why it is this narrow
///
/// A value whose type is arithmetic (or a literal) is compatible with a parameter that is arithmetic, `bool`,
/// `char`-like, or a **template parameter** — anything a template could instantiate to. It is **not** compatible
/// with a pointer or reference to a non-arithmetic type: `MyString(const char*)` cannot be built from `1231`, which
/// is the whole of the `std::string x = 123;` case. Everything else — a class parameter, a name this cannot classify
/// — answers `None`, because a conversion this layer cannot see is not a conversion the program does not have.
/// **Is this expression a string literal?** — the first significant token is one, which is what a literal *is* in
/// this grammar (a concatenated literal is several tokens, and its first is the string one).
///
/// Asked of the node rather than of its text: `"0"` is a string and `0` is a number, and a comment that contains
/// either is neither.
fn is_a_string_literal(expression: &CppSyntaxNode) -> bool {
    expression
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| {
            !matches!(
                CppTokenKind::from(token.kind()),
                CppTokenKind::Whitespace | CppTokenKind::Newline
            )
        })
        .is_some_and(|token| CppTokenKind::from(token.kind()) == CppTokenKind::StringLiteral)
}

/// **Is this type `char *`**, once the top-level qualifiers are off? `const char *` converts already, and
/// `unsigned char *` is a different target that a string literal does not convert to in any language.
///
/// Asked of the **variants**, not of a spelling: a qualifier is a wrapper here, so `char const *` and `const char*`
/// are the same structure, and a type this layer cannot see through is not a `char *`.
///
/// **`void *` is the same question in C.** A literal is `char[]` there — `char *` converts to `void *` — while the
/// type layer spells the literal `const char *` in both languages. Without this arm
/// `static void takes(void *); takes("text");` was refused as a discarded qualifier the C program does not have, on a
/// file whose whole point is that a `void *` takes any object pointer (`probes/void_star.c`).
fn is_a_char_pointer(type_of: &ComputedType) -> bool {
    let type_of = match type_of {
        ComputedType::Qualified(qualified) => &qualified.of,
        other => other,
    };
    // A reference or an array is not a pointer target: `char *&` and `char[]` are different questions.
    let ComputedType::Pointer(to) = type_of else {
        return false;
    };
    let pointee = match &**to {
        ComputedType::Qualified(qualified) => &qualified.of,
        other => other,
    };
    matches!(
        pointee,
        ComputedType::Primary(index::types::PrimaryType::Char | index::types::PrimaryType::Void)
    )
}

/// **A type written back as a spelling** — for a message, and only for the shapes a call's parameter list holds.
///
/// `param-type-check` compares an argument against a *spelling*, because that is what a declaration writes and what a
/// message has to quote. A signature the model answers as a type — the parameters of a function pointer, see
/// `param_type_check` — has to come back to that form, and this is the one place that writes one.
///
/// `None` for anything this cannot write **exactly**: a template parameter, a pack, a class written with arguments, a
/// nested function type. A caller that gets `None` stays silent, which is the direction a message must fail in.
pub fn a_spelling_of(type_of: &ComputedType) -> Option<String> {
    Some(match type_of {
        ComputedType::Primary(primary) => primary.spelling().to_string(),
        ComputedType::Named(name) => name.to_string(),
        ComputedType::Generic(_)
        | ComputedType::TemplateParameter(_)
        | ComputedType::Value(_)
        | ComputedType::Pack(_)
        | ComputedType::Function(_) => return None,
        // **C's tag is part of the spelling a message quotes** — and the inner type has to be one this can write
        // exactly, which `?` enforces.
        ComputedType::ElaboratedRecord { tag, of } => {
            format!("{} {}", tag.word(), a_spelling_of(of)?)
        }
        ComputedType::Pointer(to) => format!("{} *", a_spelling_of(to)?),
        ComputedType::Reference { to, rvalue } => format!(
            "{} {}",
            a_spelling_of(to)?,
            if *rvalue { "&&" } else { "&" }
        ),
        ComputedType::Qualified(qualified) => {
            let mut spelling = String::new();
            if qualified.is_const {
                spelling.push_str("const ");
            }
            if qualified.is_volatile {
                spelling.push_str("volatile ");
            }
            spelling.push_str(&a_spelling_of(&qualified.of)?);
            spelling
        }
        ComputedType::Array { of, extent } => format!("{}[{extent}]", a_spelling_of(of)?),
    })
}

/// **Is this expression a member reached through `->`?** — the question a borrow asks before it treats a member as a
/// subobject of a *local*: `&p->member` is a pointer into the pointee, not into `p`, and the pointee outlives the call.
pub fn an_arrow_access(expression: &CppSyntaxNode) -> bool {
    sema::resolve::member_access_of(expression).is_some_and(|access| access.arrow)
}
pub fn a_class_can_be_built_from(
    context: &CheckContext<'_>,
    class: &str,
    value: &ComputedType,
) -> Option<bool> {
    // **A target that names no class is a question this cannot answer**, and asking it is not free: the name goes to
    // the index, which resolves it, finds nothing, and falls back to a definition query and a member walk. Measured on
    // EmmyLuaCodeStyle's `LuaParser/src/File/LuaSource.cpp` — a file whose assignments are all to `int`/`size_t`
    // locals — `assign-type-check` took **963 ms**, and the calls that took it there were the ones with an empty
    // class name: `assign-type-check` asks with `class_name().unwrap_or_default()`, which is `""` for a builtin.
    //
    // `None` is the honest answer: a builtin type has no constructors to ask about, and this facility is only about
    // "does this class have a constructor that could take this value".
    if class.is_empty() {
        return None;
    }

    // **A value that is itself a class is not a question this can answer.**
    //
    // The `Some(false)` at the end of this function means *"an aggregate cannot be built from one scalar value"* —
    // which is true, and is not every case that reaches it: copy-initialisation of an aggregate from an object of its
    // own type is legal C, and it is what `div_t divided = div(7, 2);` writes. Measured on a nine-file C corpus (and
    // reproduced in `tests/checks.rs` with the declaration in a header): three findings in one function, for
    // `div`/`ldiv`/`lldiv`, where the value's type *is* the target's — through two typedefs, `div_t` → `_div_t` — the
    // conversion relation answered `Implicit` for the spelling and `Unknown` for the class, and the aggregate arm then
    // called a legal copy "does not convert".
    //
    // `parameters_that_could_accept` already refuses to decide for a non-arithmetic value; this is the same refusal one
    // level up, where the constructor loop is not there to make it.
    if !value.is_arithmetic() {
        return None;
    }

    // **The class's own members, not its whole inheritance graph.** `members_of` answers the question a *reader*
    // asks — what can be written after `.` — and walks the base chain to do it: measured on `test_module`'s
    // `import std;` file, `members_of("std::vector")` is **ten bases and 583 ms of walking**, while the class's own
    // list is 16 ms and comes back empty. This check wants one thing from the class — whether one of *its own*
    // constructors could take this value, inherited ones explicitly excluded below — so that walk is work for an
    // answer it discards.
    //
    // Measured on the same file, `assign-type-check` was **1 221 ms of a 1 497 ms diagnostic pass**, two calls of
    // this function at ~600 ms each, and a diagnostic runs on every pull: that is the latency a reader feels.
    let Known::Yes(members) = context.model.own_members_of(class) else {
        return None;
    };

    // **An empty member list is not "no constructors".** `own_members_of` answers from this file's scopes and the
    // index, so a class it knows of but has no members recorded for — a forward declaration, a class whose defining
    // file the index has not read, a class template whose members are filed under a scope this reading cannot see —
    // comes back **empty**, and reading that as "nothing can build it" is how this rule reported a class that has
    // exactly the constructor its value needs: measured, `Widget(int size)` in a second project file produced
    // `0 members []` and a finding.
    if members.is_empty() {
        return None;
    }

    // **The members declared in the class itself**: an inherited constructor is not this class's, which is the other
    // half of why the base walk was not needed — nothing it adds can be a constructor of this class.
    let mut constructors = 0usize;
    for reference in &members {
        let Some(fact) = context.index().fact(*reference) else {
            continue;
        };
        let name = fact.name.as_str();
        let is_a_constructor = name == class.rsplit("::").next().unwrap_or(class);
        // **A conversion operator is a way to build the class that has no parameter list to compare against** —
        // `operator Widget()` — so its presence means this question is not decided here.
        if name.starts_with("operator") {
            return None;
        }
        if !is_a_constructor {
            continue;
        }
        // **The constructor's parameters, structurally.** A constructor with no recorded list decides nothing (the
        // reading could not reach it), and its *facts* are what say so now — no parameter list is parsed.
        let Some(file) = context.index().path_of(reference.file) else {
            continue;
        };
        let parameters = context.index().parameter_facts_of(&file, &fact);
        if parameters.is_empty() {
            continue;
        }
        constructors += 1;

        match parameters_that_could_accept(context.index(), &parameters, value) {
            // One constructor that could take the value is enough for this rule to have nothing to say.
            Some(true) => return Some(true),
            // A parameter written in a way that decides nothing: the class may still be buildable.
            None => return None,
            Some(false) => {}
        }
    }

    // **No constructor at all is a class no value can build.** A class with no constructor is an aggregate, and an
    // aggregate cannot be initialised from a single value: `struct S { int size; }; S s = 1231;` does not compile.
    // (A braced list of matching members is a different rule and a different shape - `S s{1231}`.)
    let _ = constructors;
    Some(false)
}

/// **Whether one constructor's parameter facts hold a parameter that could accept this value** — see
/// [`a_class_can_be_built_from`] for the rule and why it is this narrow.
///
/// The facts give the two things the old spelling walk had to cut out of text: the **types** (resolved structurally)
/// and the **defaults** (`ParameterFact::default_value`), so the arity and the classification are read from the
/// declaration rather than guessed from commas and `=`.
fn parameters_that_could_accept(
    index: &ProjectIndex,
    parameters: &[index::params::ParameterFact],
    value: &ComputedType,
) -> Option<bool> {
    // The value has to be something this can classify. A class-to-class conversion is a question about two
    // declarations, and this is asked with one of them in hand.
    if !value.is_arithmetic() {
        return None;
    }

    // **One value fills one parameter.** A constructor written with two parameters cannot be built from one value,
    // unless one of them has a default — `basic_string(size_type _Count, _Elem _Ch)` takes two, `_Ty(int, int = 0)`
    // takes one. Without this, `struct S { S(int, int); }; S s = 123;` was read as buildable because `int` accepts an
    // `int`, which is the arity question answered by the wrong rule.
    if parameters.len() > 1 {
        return if parameters
            .iter()
            .any(|parameter| parameter.default_value.is_some())
        {
            None
        } else {
            Some(false)
        };
    }

    let mut any = false;
    for parameter in parameters {
        let type_of = index.parameter_type(parameter)?;
        let Some(classified) = could_take_an_arithmetic_value(&type_of) else {
            // A parameter this cannot classify decides nothing — a template parameter, an unknown name.
            return None;
        };
        any = true;
        if classified {
            return Some(true);
        }
    }
    any.then_some(false)
}

/// **Could a parameter of this type accept an arithmetic value?**
///
/// `None` for a parameter that decides nothing: a template parameter (`_Ty`, `T`), an `auto`, or a type this layer
/// cannot see through. `Some(false)` for a class by value and for a pointer, which no number converts to.
fn could_take_an_arithmetic_value(type_of: &ComputedType) -> Option<bool> {
    use crate::index::types::{ComputedType, PrimaryType};

    // **A name that stands for an arithmetic type.** A fact's builtin is a [`PrimaryType`] now, but a *name* can still
    // be one of these spellings: `read_template_arguments` answers a `Named` for a template argument the tree gave no
    // typed node (`std::vector<int>` written as tokens), and a parameter this layer could not lower keeps its text as
    // a name. The standard library's typedefs (`size_t`, `int64_t`) are names in any case — no declaration here calls
    // them builtins.
    let arithmetic = |word: &str| {
        let word = word.trim_start_matches("const").trim();
        matches!(
            word,
            "int"
                | "long"
                | "short"
                | "char"
                | "signed"
                | "unsigned"
                | "float"
                | "double"
                | "bool"
                | "wchar_t"
                | "char8_t"
                | "char16_t"
                | "char32_t"
                | "size_t"
                | "std::size_t"
                | "ptrdiff_t"
                | "int64_t"
                | "uint64_t"
                | "int32_t"
                | "uint32_t"
                | "std::int64_t"
                | "std::uint64_t"
        )
    };
    // **A template parameter takes whatever it is instantiated with** — `_Ty`, `_Elem`, `T`. Answered `None` because
    // the call decides it, not this check.
    let looks_like_a_template_parameter = |name: &str| {
        name.starts_with('_')
            || name == "T"
            || name.len() == 1
            || name.starts_with("class ")
            || name.starts_with("typename ")
    };
    let a_primary = |primary: PrimaryType| {
        if primary.is_a_placeholder() {
            None
        } else {
            Some(primary.is_arithmetic())
        }
    };

    Some(match type_of {
        ComputedType::Primary(primary) => return a_primary(*primary),
        ComputedType::Value(_) => return None,
        // **A name with no arguments is a class by value** — `MyString(Widget)` cannot take a number — unless it is
        // one of the standard arithmetic spellings (`size_t`, `int64_t`), which are names rather than builtins.
        ComputedType::Named(name) => {
            if arithmetic(name) {
                true
            } else if looks_like_a_template_parameter(name) {
                return None;
            } else {
                false
            }
        }
        ComputedType::Generic(_) => false,
        ComputedType::TemplateParameter(_) => return None,
        // **A pointer is not an arithmetic value; a reference to one is.** `const int&` binds an `int`, so the reference
        // case asks about the type behind it — but `const char*` is a pointer, and an `int` does not convert to it.
        ComputedType::Pointer(_) => false,
        ComputedType::Reference { to, .. } => match &**to {
            ComputedType::Primary(primary) => return a_primary(*primary),
            ComputedType::Named(name) => {
                if arithmetic(name) {
                    true
                } else if looks_like_a_template_parameter(name) {
                    return None;
                } else {
                    false
                }
            }
            ComputedType::Qualified(qualified) => {
                return could_take_an_arithmetic_value(&qualified.of);
            }
            ComputedType::Generic(_) => false,
            _ => return None,
        },
        ComputedType::Qualified(qualified) => {
            return could_take_an_arithmetic_value(&qualified.of);
        }
        // **C's tag is transparent** — `struct int` is not a spelling, and what the tag wraps is the type in question.
        ComputedType::ElaboratedRecord { of, .. } => return could_take_an_arithmetic_value(of),
        ComputedType::Array { .. } | ComputedType::Function(_) => false,
        ComputedType::Pack(of) => return could_take_an_arithmetic_value(of),
    })
}

/// **Run every check, in the order a consumer should show them**, and answer what they found.
///
/// The list is the registry: a check that is not here does not run. See the module documentation for why these are
/// typed calls rather than closures with an index.
pub fn run(context: CheckContext<'_>) -> Vec<Finding> {
    let mut context = context;

    // **A reading the parser could not finish gets no semantic findings.**
    //
    // Every rule below asks the tree and the index about a *program*, and a tree with a syntax error is not the
    // program: the parse recovered somewhere, and what it recovered into is a guess. Measured on a nine-file C corpus:
    // a single unread construct (`__typeof__(struct point) origin = {1, 2};`) left one file's summary unusable and
    // produced **20 findings** — every call and every member in it "not declared", not one of them about the reader's
    // code. Nothing is hidden by this: the parse errors are published by the channel built for them
    // (`FileDiagnostics::errors`, which `diagnose_file` sends first), and the text-level rules below still run — an
    // include that is not on the search path and a macro redefined are facts about the file whoever could parse it.
    run_check::<include_cleaner::IncludeCleaner>(&mut context);
    run_check::<include_not_found::IncludeNotFound>(&mut context);
    // **A type used but not included** — see the module. It runs first because the fix it exists for is a fix, and the
    // finding is only worth the noise if it can name where the type comes from.
    run_check::<missing_include::MissingInclude>(&mut context);
    run_check::<macro_redefined::MacroRedefined>(&mut context);
    run_check::<keyword_macro::KeywordMacro>(&mut context);
    // **A type spelling nothing declares** — see the rule. It runs beside `missing-include`, which owns the other
    // half of the question (a declaration that exists, in a header this file never included).
    run_check::<unresolved_type::UnresolvedType>(&mut context);
    run_check::<macro_parentheses::MacroParentheses>(&mut context);
    if !context.errors.is_empty() {
        return context.findings.take();
    }

    // **`syntax_error` is NOT run, and this is where the duplicate was.**
    //
    // It is the one check that does not reason about the program — it republishes what the parser already answered —
    // and those answers are **already a channel of their own**: `FileDiagnostics::errors` carries
    // `cooked.diagnostics`, which `handlers::diagnostic::diagnose_file` publishes first. Running the check as well
    // put every parse error on the wire **twice**, which is what was reported and what
    // `handshake.rs`'s `a_pulling_client_gets_a_report_and_not_null` asserts against:
    //
    // ```text
    // PROBE channels: errors=1 checks=1 notes=0   →   final: 2 items, both `expected \`;\``
    // ```
    //
    // One error from the channel built for it, one from the check that copies it. The fix is not to stop publishing
    // either one — it is to stop having two. `errors` is the one kept, because it is the channel that carries the
    // parser's own diagnostics and the `unplaced` count with them; the check is left in the tree, compiled and
    // documented, for the reader who wants to know how the two ever came apart. `DiagnosticCode::SyntaxError` is
    // still the code every parse error is published under, and `syntax_error_is_reported` still passes, because it
    // collects `errors` as well as `checks`.
    //
    // The **order** that check's own note argues for is kept by construction: `diagnose_file` chains `found.errors`
    // before `check_findings`, so a reader is still told what to fix before what the fixed text will still be wrong
    // about.
    //
    // `include_not_found`, `macro_redefined` and `macro_parentheses` are **not** here: they read the file's text rather
    // than the tree, so they run at the top of this function, where a file that did not parse still gets them.
    run_check::<module_semantics::ModuleSemantics>(&mut context);
    run_check::<unused::Unused>(&mut context);
    // **The style rules**, named after clang-tidy's own — see each module for what it will say and why it is worth saying.
    // They are registered and do nothing yet: a rule with a name, a code and a test is what the next pass fills in.
    run_check::<braces_around_statements::BracesAroundStatements>(&mut context);
    run_check::<use_nullptr::UseNullptr>(&mut context);
    run_check::<concept_not_satisfied::ConceptNotSatisfied>(&mut context);
    run_check::<contract_placement::ContractPlacement>(&mut context);
    run_check::<override_nonexistent::OverrideNonexistent>(&mut context);
    run_check::<final_misplaced::FinalMisplaced>(&mut context);
    run_check::<final_hierarchy::FinalHierarchy>(&mut context);
    run_check::<abstract_class_instantiated::AbstractClassInstantiated>(&mut context);
    run_check::<pure_virtual_not_overridden::PureVirtualNotOverridden>(&mut context);
    run_check::<use_override::UseOverride>(&mut context);
    run_check::<simplify_boolean_expr::SimplifyBooleanExpr>(&mut context);
    run_check::<else_after_return::ElseAfterReturn>(&mut context);
    run_check::<cstyle_cast::CStyleCast>(&mut context);
    run_check::<use_auto::UseAuto>(&mut context);
    // `macro_parentheses` is **not** here: it reads macro facts rather than the tree, so it runs with the other
    // text-level rules at the top of this function — where a file that did not parse still gets it.
    // **The first rule that cannot be written from the text**: whether `if (x)` is a conversion depends on `x`'s **type**,
    // which is the scope tree and the index, not the spelling.
    run_check::<implicit_bool_conversion::ImplicitBoolConversion>(&mut context);
    run_check::<access_invisible::AccessInvisible>(&mut context);
    run_check::<missing_return::MissingReturn>(&mut context);
    run_check::<assignment_in_condition::AssignmentInCondition>(&mut context);
    run_check::<unnecessary_branch::UnnecessaryBranch>(&mut context);
    run_check::<undefined_field::UndefinedField>(&mut context);
    run_check::<undefined_name::UndefinedName>(&mut context);
    run_check::<redefinition::Redefinition>(&mut context);
    run_check::<argument_count::ArgumentCount>(&mut context);
    run_check::<param_type_check::ParamTypeCheck>(&mut context);
    run_check::<assign_type_check::AssignTypeCheck>(&mut context);
    run_check::<bitfield_width::BitfieldWidth>(&mut context);
    run_check::<deref_type_check::DerefTypeCheck>(&mut context);
    run_check::<return_type_mismatch::ReturnTypeMismatch>(&mut context);
    // The rule that needs an expression origin: `return s;` is a defect or not depending on whether `s` is a local, a
    // parameter or a static - a question about the scope tree rather than about the spelling.
    run_check::<dangling_return::DanglingReturn>(&mut context);
    // The same origin analysis, asked about a member instead of a `return`: a view of a by-value parameter, or of a
    // temporary, outlives what it refers to.
    run_check::<dangling_field::DanglingField>(&mut context);
    // The third rule of the lifetime family: a pointer read after its memory was freed, including a free written in
    // another function and recorded on that function fact.
    run_check::<use_after_free::UseAfterFree>(&mut context);
    // **The Unreal Engine conventions**, which only a project that says it is engine code runs — see `[unreal]`.
    run_check::<ue_naming::UeNaming>(&mut context);
    run_check::<ue_generate_body::UeGenerateBody>(&mut context);
    run_check::<ue_generated_header::UeGeneratedHeader>(&mut context);
    run_check::<ue_macro_scope::UeMacroScope>(&mut context);
    run_check::<ue_specifier::UeSpecifier>(&mut context);
    run_check::<ascend_kernel::AscendKernel>(&mut context);

    context.into_findings()
}

/// **The member access a callee is the name of** — `push_back` in `v.push_back(…)`.
///
/// `member_access_of` answers for the **node that holds the operator**, and a call's callee is the identifier to its
/// right: the access is the parent. Walking up a couple of levels rather than asserting the shape keeps this honest for
/// the grammar's other spellings (`(*p).f`, `a.b.f`), where the callee's parent is not always the outermost access.
///
/// **The walk stops at the call that owns the callee.** A member access *above* it is the enclosing postfix
/// expression, in which this call is the **object** — `Manager::instance().init(4)` and `make(1).count()` both have
/// their call in that position — and reading it answers "this call is the member call of a name written after it".
/// Measured on a production project, twice in one file: `init` was judged against `instance()`'s zero arguments
/// ("needs 1 and this call passes fewer") and `count` against `make`'s one ("takes 0 and this call passes more"),
/// for two calls that pass exactly what they should.
pub fn member_access_above(node: &CppSyntaxNode) -> Option<sema::resolve::MemberAccess> {
    let mut current = Some(node.clone());
    for _ in 0..3 {
        let node = current?;
        if let Some(access) = sema::resolve::member_access_of(&node) {
            return Some(access);
        }
        let parent = node.parent()?;
        if CppCallExpr::can_cast(parent.kind().into()) {
            return None;
        }
        current = Some(parent);
    }
    None
}
/// **Is this expression the literal `0`** — the null pointer constant, which converts to every pointer type?
///
/// `return 0;` in a function declared to return `int *`, `int *p = 0;`, `f(0)` for a pointer parameter: all three are
/// programs every compiler accepts, and the conversion relation cannot say so because it is handed a *type* and `0`
/// is a fact about the value. This is the one place that fact is read, so the rules that judge conversions ask it
/// rather than each growing its own spelling test.
///
/// A **literal node**, not a trimmed string: the parser has a node for a literal, and its text is its token, so this
/// cannot see a `0` inside a comment or a `"0"` string, which a text test could.
pub fn a_literal_zero(expression: &CppSyntaxNode) -> bool {
    CppLiteralExpr::cast(expression.clone()).is_some_and(|literal| {
        literal
            .get_literal_token()
            .is_some_and(|token| token.get_literal_text() == "0")
    })
}
