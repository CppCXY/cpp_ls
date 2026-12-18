//! Reading and writing [`FileSummary`] as bytes, so the index survives a restart.
//!
//! # Why the format is written by hand
//!
//! A summary is a flat list of small records with five field types between them: a `u32`, a `u64`, a length-prefixed
//! string, a `SourceRange`, and a handful of enums. `serde` plus a binary format would generate the same bytes with
//! a build dependency, an attribute on every type, and a version negotiation nobody can read — and the schema is
//! That is the design's to define, not a macro's. The project has already made this trade once, in
//! `include/paths.rs`, for the same reason.
//!
//! # The one rule that matters
//!
//! **A byte stream that does not parse is an error, never a default.** Every read is checked against the length
//! that is left, and a truncated or corrupt entry is rejected rather than half-read into a summary with plausible
//! facts. A cache is an optimisation: a miss costs a re-parse, while a *wrong* entry costs a wrong answer that
//! nobody can see — which is the wrong-tree failure the crate's tests exist for.
//!
//! # What is not in the format
//!
//! No path is validated, no range is checked against a file length, and nothing here knows what a `DeclFact` means.
//! This module's contract is exactly "the values that went in come out", and it is tested by round-tripping a
//! summary that uses every field rather than by inspecting bytes — a byte-level test would pin the encoding without
//! saying anything about whether it is *correct*.

use crate::DeclModifiers;
use crate::DeclaredType;
use crate::DirectiveKind;
use crate::FORMAT_VERSION;
use crate::READING_FINGERPRINT;
use crate::index;
use crate::index::types::{ArrayExtent, ComputedType, FunctionType, PrimaryType, QualifiedType};
use crate::macros;
use crate::preprocess;
use crate::sema::types::RecordTag;
use crate::summary;
use cpp_parser::CppSyntaxId;
use smol_str::SmolStr;
use std::path::PathBuf;
use std::sync::Arc;

use cpp_parser::SymbolKind;
use cpp_parser::{MacroBody, SourceRange};

use crate::cache::SummaryKey;
use crate::index::CookedFile;
use crate::preprocess::directive::IncludeForm;
use crate::summary::CookedDiagnostic;
use crate::summary::{
    Access, ConditionalRegion, ConstraintArgument, DeclFact, DeclKind, FactGuard, FileSummary,
    GuardBranch, IncludeFact, MacroFact, MacroKind, MacroScopeReading, ModuleDependency,
    ModuleReading, SummaryGuards, TranslationUnit, TuEvent, TuFrame,
};

/// The eight bytes a summary file starts with.
///
/// A magic number so that reading the wrong file is a loud error rather than a plausible summary: a cache
/// directory can be pointed at a truncated write, a zero-length file, or something else entirely, and the one
/// thing this format must never do is invent facts from bytes that were never written as facts.
const MAGIC: &[u8; 8] = b"CPPLSSUM";

/// The version of the *byte format*, separate from [`crate::FORMAT_VERSION`].
///
/// `FORMAT_VERSION` is part of the cache key and answers "was this written by a producer whose answers are still
/// right?". This answers a narrower question — "can these bytes be read by this decoder at all?" — and the two
/// change for different reasons: adding a fact field bumps both, while reordering the fields of one record bumps
/// only this one.
///
/// It is written into the file as well as into the key, because a decoder can be handed a file it did not
/// choose: a caller that computed a key with the wrong format version, or a stale directory. Reading the number
/// back is what makes that a rejected read instead of a misread one.
///
/// # Version 2
///
/// The key lost its `macro_env_hash`, so the header record lost a `u64`. `FORMAT_VERSION` deliberately did **not**
/// move with it: removing a component from the key can only make an old entry unreachable, never mis-served,
/// because the stored key is compared against a freshly computed one before the summary is used. The two numbers
/// move for different reasons, and that is the reason this one exists.
///
/// # Version 3
///
/// An include fact gained `is_next`, so a `#include` record gained a flag. It is stored for one reason: a stored
/// `resolved` is re-checked against the filesystem before it is used — the key cannot name which candidate paths
/// exist — and a re-check that skipped candidates differently from the search that produced the answer would be
/// checking something else. See [`crate::summary::IncludeFact::as_include`].
///
/// # Version 4
///
/// A macro fact gained `kind`: an `#undef` is a fact about a macro name's history in exactly the way a `#define`
/// is, and a table that only remembers definitions cannot answer "is this name a macro here" — it can only
/// answer "was it ever one".
///
/// # Version 5
///
/// A declaration fact gained `type_of`: the type a variable was written with, which is what a member access has
/// to know to get from `widget` to `Widget`.
///
/// # Version 6
///
/// A declaration fact gained `clean` — that is the bump to version 7: whether a diagnostic fell inside the
/// declaration the fact was written in. It is a fact about the *file's text* rather than about the language, which
/// is why it belongs here and not in a query — and it is stored rather than recomputed because a consumer of a
/// summary no longer has the tree the errors came from.
///
/// # Version 7
///
/// A declaration fact gained `local` — the bump to version 8: whether the declaration was written inside a
/// function body, a block or a lambda, so that a name lookup across files can leave it out instead of offering a
/// name the reader cannot see. (The headings name the version a change came *from*; the number below is the one
/// the bytes carry.)
///
/// # Version 8
///
/// A declaration fact gained `returns` — the bump to version 9: the type a **function** returns, which is what a
/// *call* has where the function's own name has no type at all. A trailing return type is why it is a field of its
/// own rather than a reading of `type_of`: `auto make() -> Widget` spells the type after the parameter list.
/// (The headings name the version a change came *from*; the number below is the one the bytes carry.)
///
/// # Version 9
///
/// A macro fact gained `settles_the_name` — the bump to version 10: whether the conditional the fact is written in
/// cannot change **whether the name is a macro** afterwards (the `#ifndef NAME / #define NAME` idiom and a region
/// whose every branch agrees). A byte per macro fact, and the field is a conclusion drawn from this file's own
/// directives, so no other file's text can change it.
///
/// # Version 10
///
/// A summary's guards gained the **conditional structure** — the bump to version 11: for each region, the branches
/// written for it with the condition each asks, the body each guards, and the region it is nested in. Until now a
/// summary held a region's *span* and nothing else, which is enough to say "this fact is inside an `#if`" and not
/// enough to ask whether that `#if` was taken. The question is stored rather than answered because the answer
/// depends on the compilation (`-D`s, `-std=`, the compiler's predefined names) while the summary's key does not —
/// see [`crate::summary::SummaryGuards`]. Only [`CODEC_VERSION`] moves: an old entry is unreachable, not wrong.
///
/// # Version 11
///
/// A macro fact gained `value` — the bump to version 12: the macro's body **when it is one integer literal**,
/// which is the only body a condition can read a number out of (see [`crate::summary::MacroFact::value`]). It is
/// stored for the same reason the conditions are: the walk that evaluates them has to know what a header defined
/// before the point it is asking about, and a fact without a value answers `defined(NAME)` while leaving
/// `#if NAME` — and therefore `#if __cplusplus >= 201703L && _GLIBCXX_USE_CXX11_ABI` — undecidable. Only
/// [`CODEC_VERSION`] moves: this is a new field on a fact, not a different answer from the same text.
/// # Version 12
///
/// A summary's guards gained `own_guard` — the bump to version 13: which region the file's **own include guard**
/// opens, when it has one. The index already treated the facts guarded by exactly that region as unconditional
/// (`deguard_the_files_own_guard`); storing the index is what lets a *walk* extend the same rule to the facts
/// nested inside it, which is where a real header puts everything — `#ifndef GUARD / #define GUARD` and then a file
/// full of `#if __cplusplus` blocks. Without it those blocks are evaluated against a state in which the guard has
/// already defined its own name, and a `#ifndef GUARD` read second is false. Only [`CODEC_VERSION`] moves.
///
/// # Version 13
///
/// A summary gained `macro_readings` — the bump to version 14: the places where a **scope** came out of a macro's
/// replacement list rather than out of the file's own braces, each with the body it was read from. This is the one
/// field in a summary whose evidence is in another file (`_STD_BEGIN`'s `namespace std {` is in `yvals_core.h`,
/// and it scopes every declaration in MSVC's `<vector>`), so it is also the one field a consumer may need to
/// *check* rather than trust — see [`crate::summary::MacroScopeReading`]. Only [`CODEC_VERSION`] moves: the key is
/// still the text and the compilation context, so an entry written before this field existed is unreachable rather
/// than wrong, and `cache.rs`'s rule about the macro environment stands.
///
/// # Version 14
///
/// A fact's `type_of` is now read from the **syntax** rather than assembled out of the declaration's text — the
/// bump to version 16. The field is the same field, and the change is what it may contain: the text-based reader
/// left declaration specifiers in (`const [[nodiscard]] constexpr size_type`), cut a template argument list in the
/// wrong place (`Point>` for `std::vector<Point>`), and could put a keyword where a type goes
/// (`friend constexpr iter_difference_t`). Measured on the MinGW standard-library closure, 30 185 declarations:
/// **11 spellings that are not types before, 0 after**.
///
/// This one *does* move [`FORMAT_VERSION`] as well, and the reason is the opposite of the usual one: the bytes of an
/// old entry still decode, so an old entry is not unreachable — it is **wrong**, and every consumer of `type_of`
/// (a member access's class, a completion's list, a hover's answer) would be reading a spelling the current reader
/// would never write. "An entry that decodes but says something the producer no longer believes" is exactly what
/// [`FORMAT_VERSION`] is for, so both numbers move and the old cache is dropped on sight.
///
/// # Version 15
///
/// A fact gained `parameters` — the bump to version 17: **the names a class template declares its parameters with**,
/// which is what turns a member's own `_Ty&` into `int&` once a use says what `_Ty` is. It is stored rather than read
/// when it is wanted because the declaration is usually in *another file*: a member query holds `a.cpp`, the
/// parameters are written in `<vector>`, and the index keeps summaries rather than the text they came from.
///
/// Only [`CODEC_VERSION`] moves, which is the ordinary case for a new field: an entry written before it existed has
/// no parameters for its class templates, so its members' types stay `_Ty&` — a *weaker* answer rather than a wrong
/// one, and the reader rejects it on the version number anyway.
///
/// # Version 18
///
/// A fact gained `parameter_list` — the parameters a **function** was declared with, as the file spells them
/// (`(_Ty* _First, size_type _Count)`), which is what a completion's detail line shows beside a name from another
/// file. Until now every function in the index was described as `returns (…)`: the fact had a return type and
/// nothing else, so a popup listing a hundred standard-library names could not tell `std::format` from
/// `std::format_to`.
///
/// Only [`CODEC_VERSION`] moves: an entry written before it existed has no parameter list, and the detail line
/// falls back to the `(…)` it used to print — a weaker answer, not a wrong one.
/// # Version 23
///
/// A unit frame gained `visit_once` — the bump to version 24: whether the file writes `#pragma once`, so that a
/// renderer can **emit** the line. Until now the pragma was recognised (the walk uses it to skip a second visit) and
/// never produced: a cook sees only the file it is cooking, and a header that is nothing but directives contributes
/// no token to be cooked, so its `#pragma once` never reached the stream.
///
/// Measured on `#include <vector>`: the compiler's stream has **54** of them, and the first difference between the
/// two readings was a `#pragma` — every compiler emits the pragma of each file it enters, so the line is how a
/// reader sees which files a compilation read.
///
/// Only [`CODEC_VERSION`] moves: the field is new, so an entry written before it decodes with the frame's flag
/// unset, which is a weaker answer (a missing `#pragma` line) rather than a wrong one — and the reader rejects the
/// older version anyway.
/// A declaration fact gained `in_namespace` — the bump to version 25: the namespaces a **local** sits inside,
/// so that a type a body writes can be looked up from somewhere. Measured on one file's closure, **25** type
/// names were unplaceable for want of it, every one of them declared inside a namespace the fact did not
/// record. The reader rejects an older version, so the field needs no compatibility arm: an entry written
/// before it has no answer to give, and `None` would be the wrong one — it says "only the file encloses this",
/// which is exactly what a standard-library local is not.
///
/// # Version 26
///
/// A declaration fact gained `pattern` — the bump to version 26: the class's own name as its declaration wrote it,
/// when that name carries a pattern (`shared_ptr<_Ty>` for `struct atomic<shared_ptr<_Ty>>`). See
/// [`crate::DeclFact::pattern`] for the wrong answer it exists to remove.
///
/// **The version is the point of this note, not the field.** The first attempt at the field added the bytes to the
/// encoder and the decoder and left the number alone, on the reasoning that the layout change is what a reader
/// notices. What a reader actually notices is the number: an entry written before the field decodes with the new
/// layout as if it had one, every field after `pattern` shifts, and the answer is not "no pattern" but **whatever
/// happens to sit at that offset**. Measured: the same probe answered every candidate `pattern: None` on a warm
/// store and produced the right values when the store was cold — the same command, two answers, which is the shape
/// of a layout bug and not of a logic one.
///
/// So the number moves, the old entries are dropped on sight, and the field is what the reader sees.
///
/// # Version 30
///
/// A declaration fact gained `parameter_defaults` — the bump to version 30: what each template parameter defaults to,
/// in the declaration's order (`["", "allocator<_Ty>"]`). It is what a use that writes fewer arguments than the
/// declaration has parameters needs: `std::vector<int>` names one of two, and a member whose type is written with the
/// second (`allocator_traits<_Alloc>::reference` is `_Alloc::value_type&`) answered a spelling that exists nowhere the
/// reader is standing. Measured on `auto lineStartOffset = _lineOffsetVec[line]`: the alias chain followed every hop
/// correctly and stopped at `_Alloc::value_type&`; with the default it reaches `std::size_t&`. See
/// [`crate::DeclFact::parameter_defaults`] and [`crate::substituted_spelling_with_defaults`].
///
/// # Version 34
///
/// A macro fact's `body_range` for a definition with **no replacement list** became a **zero-length** range at the end of
/// the name, where it used to be the trivia after the name. The old value was not an empty body: for an include guard
/// followed by a comment block it was the whole comment — measured on `c-project/include/corpus.h`, where `#define
/// CORPUS_H` carried 355 bytes of "body" and `macro-parentheses` read the comment's `:` as an operator and told the reader
/// to write `#define CORPUS_H(…) (…)`. The number moves because a cached entry holds the old range, and the reader cannot
/// tell an old 355 from a new one.
///
/// # Version 35
///
/// A declaration fact gained `reflection` — the annotation it was written under and its specifiers, read from the file's
/// text because the macros expand to nothing. A hover on a `UPROPERTY` member and the `ue-specifier` rule both need it,
/// and neither can recover it from the tree. An entry written before this describes every declaration as unannotated,
/// which is a wrong answer rather than an old one — the case this number exists for.
///
/// # Version 36
///
/// A declaration whose type is an **unnamed class body** — `union { … } U;` — now records `type_of`, spelled by the
/// scope the parser gives the anonymous type's own members (`MarkEvent::U`), where it recorded nothing before. An old
/// entry says the member has no type, which stops every access through it: measured on `EmmyLuaCodeStyle`,
/// `e.U.Start.Kind` answered "the type of `e.U` is not known here". The field is the same one, so the layout is
/// unchanged and only a re-read fills it — which is precisely what a version bump costs and what it is for.
///
/// # Version 38
///
/// A declaration fact gained `returns_in_the_class` — the operator return spelling `returns` refuses when the class
/// body declares that name (`reference operator[]`). See [`crate::DeclFact::returns_in_the_class`]: without it, a
/// subscript on a `std::vector` answers `Unknown`, because the only reader that can resolve `reference` is the one
/// holding the class, and it needs the spelling to do it. An entry written before this holds `None` for every
/// declaration, which is the answer that stops the subscript — a wrong answer rather than an old one.
///
/// # Version 39
///
/// **A summary's guards gained `visit_once`** — whether the file writes `#pragma once`, which is what a walk reads to
/// decide that a second `#include` must not re-enter it. The field was recorded on a unit's *frame* (version 24) and
/// on the summary in memory, and it was never written here: every summary read back from the cache said `false`, so a
/// warm start re-entered every `#pragma once` header at every inclusion. Measured on `EmmyLuaCodeStyle`: one program's
/// stream held `CodeFormatCore/Format/Types.h` **18 times** (919 228 tokens and 1 404 file entries, against 742 907 and
/// 206 from a cold start), the class it declares answered **108 members with 18 named `EndLine`**, and a hover drew
/// one identical line per copy — the report this number is for. An entry written before this is a wrong answer for
/// every `#pragma once` header, not a missing one, which is what moves the number.
/// # Version 40
///
/// A declaration fact gained its **enumerator** byte, written last — see [`DeclFact::enumerator`]. A fact
/// decoded from an older summary is not wrong about its other fields; it simply answers `false`, which is the
/// answer that made an anonymous enum's members look like variables.
///
/// # Version 44
///
/// **A declaration fact's type is one handle per field, with no spelling beside it.** The record used to write
/// `type_of`/`returns` as optional strings *and* their handles; the strings are gone from [`DeclFact`], and the
/// spelling lives only in the summary's type table (or, for a cooked reading, in that record's own table). An entry
/// written before this has two string fields where this decoder expects the second handle, so the whole record is
/// unreachable — which is what a version bump is for.
///
/// # The `DeclaredType` enum, and why the number did not move again
///
/// The two handles became one enum-valued field per type ([`DeclaredType`]), because a synthesized fact carries a
/// `ComputedType` where an ordinary one carries a `TypeId`. **The bytes did not move**: the writer still emits the
/// same two `u32`s in the same places — a stored handle as itself, a computed or absent type as `NONE` — and the
/// reader maps `NONE` back to `DeclaredType::None`. An entry written before the enum therefore decodes into the same
/// facts it always did, so [`CODEC_VERSION`] stays where it is.
///
/// # Removing `DeclDetail::parameter_facts`, and why the number still did not move
///
/// That field was a **build-time** duplicate of the summary's parameter table: [`put_declaration`] never wrote it and
/// the decoder never read it, so deleting it changes the in-memory shape of a fact and not one byte of the record.
/// Parameter facts travel exactly where they always travelled — in the summary's `ParamsStore`, written by
/// [`put_params_store`] — and a decoded detail has no build-time copy (it never did). A **cooked reading** is a
/// different record with its own table, which is new, so [`COOKED_VERSION`] moved to 8.
///
/// # Version 45
///
/// **A declaration fact carries the parameter list's own `...`** — see [`DeclFact::variadic_parameters`]. It is the
/// list's token rather than a parameter's flag (`void f(int, ...)` has one parameter and the marker beside it, and
/// `void f(...)` has none), so the parameter table cannot answer it and a view/synthetic fact has no table at all. The
/// byte is appended after the definition/enumerator flags. An entry written before this would decode the byte from
/// whatever follows, so the record is refused rather than misread — the ordinary case for a new field, which is what
/// moving the number is for. A cooked reading and a unit's filed facts carry the same declaration record, so their
/// numbers move with it ([`COOKED_VERSION`] 9, [`crate::cache::unit_codec::UNIT_CODEC_VERSION`] 8).
///
/// # Version 46
///
/// **The type table can hold a C record's tag** — see `EncodedTypeKind::ElaboratedRecord`. The tag was previously
/// dropped at the declaration reader, so this is the first record that can write it; the new kind is the explicit
/// discriminant `11`, with the tag as its own byte. An older build refuses the record on its version rather than
/// reading the kind as a node of a different shape. A cooked reading and a unit's filed facts carry the same type
/// table, so their numbers move with it ([`COOKED_VERSION`] 10).
///
/// # Version 47
///
/// **A fact carries its types as values, not as handles into a table.** The `TypeStore`/`TypeTable` pair is gone:
/// each declaration record writes its `type_of` and `returns` as an [`ENCODED_COMPUTED_TYPE`] value (or a zero byte
/// for "no type"), and each parameter record writes its type the same way. A record written before this holds two
/// `u32` handles where this decoder expects type values, so it is refused rather than misread. A cooked reading and
/// a unit's filed facts carry the same declaration and parameter records, so their numbers move with it
/// ([`COOKED_VERSION`] 11, [`crate::cache::unit_codec::UNIT_CODEC_VERSION`] 9).
///
/// # Version 48
///
/// **A declaration fact carries its template-head constraints structurally** — see [`crate::ConstraintFact`]. After
/// the display spellings, the record writes one optional fact per parameter: its concept name and its type arguments
/// as [`ENCODED_COMPUTED_TYPE`] values. That is the form the `concept-not-satisfied` check reads, so a call site no
/// longer splits the spelling and parses the arguments back into types. A record written before this has the
/// `requires_clause` field where this decoder expects the first structured slot (or a count of zero followed by the
/// clause's presence byte), so it is refused rather than misread — the ordinary case for a field inserted after the
/// constraint strings. A cooked reading and a unit's filed facts carry the same declaration record, so their numbers
/// move with it ([`COOKED_VERSION`] 12, [`crate::cache::unit_codec::UNIT_CODEC_VERSION`] 10).
/// # Version 49
///
/// **An array type carries its bound structurally** — see [`crate::index::types::ArrayExtent`]. Where version 48
/// wrote a presence byte for `Option<u64>` (`0` for `[]` and for a dimension the reader could not evaluate, `1` and a
/// `u64` for a literal), the array record now writes `0` for `[]`, `1` and a `u64` for a literal, and `2` and a
/// string for a **named or expression dimension** — `COUNT`, `('z' - 'a' + 1)`. Tags `0` and `1` keep their old
/// meaning, so the extension is readable in one direction; a record written before it holds `0` where a name would
/// be, which is exactly the answer this version stops accepting as equivalent. A cooked reading and a unit's filed
/// facts carry the same declaration and parameter records, so their numbers move with it
/// ([`COOKED_VERSION`] 13, [`crate::cache::unit_codec::UNIT_CODEC_VERSION`] 11).
///
/// # Version 50
///
/// **A constraint's arguments are typed as arguments, not as types** — see [`crate::ConstraintArgument`]. Version 48
/// wrote every concept argument as an [`ENCODED_COMPUTED_TYPE`] value, so `template <SomeConcept<42> T>` recorded
/// `42` as a type *named* `42`; the record now writes a tag per argument, `1` for a type (the bytes version 49
/// wrote) and `2` for a value followed by its text. An old record that holds a value argument decodes as a type,
/// which is a wrong answer rather than a missing one, so the whole record is refused on the number. A cooked
/// reading and a unit's filed facts carry the same declaration record, so their numbers move with it
/// ([`COOKED_VERSION`] 14, [`crate::cache::unit_codec::UNIT_CODEC_VERSION`] 12).
/// 54: a qualified declarator whose first segment is a template-id (`A<T>::f`) was read as another word of the
/// declaration's type, so its summary filed a function named after the return type. A summary written before this has
/// the wrong name and return type and is refused rather than served.
/// 55: each module reading now carries the **re-export flag** on its module, header-unit and partition edges. A
/// summary written before it cannot distinguish `import m;` from `export import m;`, so it would expose names the
/// importer cannot write; the record is refused instead of being served with the difference lost.
/// 56: each edge also carries whether it was written in the **private module fragment**, and the module reading
/// carries the fragment's start offset. A record from before it would expose private-fragment declarations and
/// includes to importers, so it is refused rather than served with the old visibility.
/// 57: each edge also carries the **preprocessor guard and source offset** of its import declaration. A record
/// from before it cannot tell `#if 0 / import m; / #endif` from an unconditional import, so it would expose a module
/// the translation unit does not import; it is refused rather than served with the old visibility.
/// 58: a declaration fact carries a using-declaration's **qualified target**. Without it an exported
/// `using N::X;` has only the synonym visible, while the alias/class it stands for stays hidden in the
/// module's header; type and member queries then stop one step short of the declaration.
pub const CODEC_VERSION: u32 = 58;

/// **The version of the `ComputedType` grammar written inside a fact or parameter record.**
///
/// Every encoded type is introduced by this byte (and `0` alone means [`crate::DeclaredType::None`]), so a future
/// change to the tag table can be read as a different grammar instead of as a node of the old one. The value is
/// written beside each type rather than once per file: a record is decoded independently, and a type is the unit
/// that changed.
pub(crate) const ENCODED_COMPUTED_TYPE: u8 = 1;

/// **The tag that introduces one [`crate::ConstraintArgument`]** — a type or a value.
///
/// A type keeps the byte version 49 already wrote ([`ENCODED_COMPUTED_TYPE`]), so a type argument's bytes are
/// unchanged; a value is the new tag `2` followed by the argument's text. The distinction is on the record because
/// a decoder cannot tell `42`-as-a-type from `42`-as-a-value in the type grammar — that was the defect.
const CONSTRAINT_ARGUMENT_IS_A_TYPE: u8 = ENCODED_COMPUTED_TYPE;
const CONSTRAINT_ARGUMENT_IS_A_VALUE: u8 = 2;

/// Write a summary as bytes.
///
/// The encoding is little-endian throughout, which is what every target this runs on uses in practice; the
/// alternative is a byte-order marker per file for a case that does not arise.
pub fn encode(summary: &FileSummary) -> Vec<u8> {
    let mut out = Vec::with_capacity(256 + summary.declarations.len() * 48);

    out.extend_from_slice(MAGIC);
    put_u32(&mut out, CODEC_VERSION);
    put_u32(&mut out, summary.key.format_version);
    put_u64(&mut out, summary.key.content_hash);
    put_u64(&mut out, summary.key.context_hash);
    put_u64(&mut out, summary.key.env_hash);
    put_u64(&mut out, summary.key.reading_fingerprint);

    put_path(&mut out, &summary.path);

    put_u32(&mut out, summary.declarations.len() as u32);
    for fact in &summary.declarations {
        put_declaration(&mut out, fact);
    }

    put_u32(&mut out, summary.macros.len() as u32);
    for fact in &summary.macros {
        put_macro(&mut out, fact);
    }

    put_u32(&mut out, summary.includes.len() as u32);
    for fact in &summary.includes {
        put_u8(&mut out, include_form_code(fact.form));
        put_str(&mut out, &fact.spelling);
        put_u8(&mut out, u8::from(fact.is_next));
        match &fact.resolved {
            Some(path) => {
                put_u8(&mut out, 1);
                put_path(&mut out, path);
            }
            None => put_u8(&mut out, 0),
        }
        put_range(&mut out, fact.range);
        put_u32(&mut out, guard_code(fact.guard));
    }

    put_u32(&mut out, summary.guards.regions.len() as u32);
    for region in &summary.guards.regions {
        put_range(&mut out, *region);
    }

    put_u32(&mut out, summary.guards.conditionals.len() as u32);
    for conditional in &summary.guards.conditionals {
        put_u32(&mut out, conditional.branches.len() as u32);
        for branch in &conditional.branches {
            put_u8(&mut out, conditional_kind_code(branch.kind));
            put_opt_str(&mut out, branch.condition.as_deref());
            put_range(&mut out, branch.body);
            put_range(&mut out, branch.range);
        }

        // `None` is written as `u32::MAX`, the same spelling a fact's `FactGuard::Unconditional` uses for "no
        // region": an index no file can have, rather than a number that means something else in another field.
        put_u32(&mut out, conditional.parent.unwrap_or(u32::MAX));
    }

    put_u32(&mut out, summary.guards.own_guard.unwrap_or(u32::MAX));
    put_u8(&mut out, u8::from(summary.guards.visit_once));

    // The readings come last, and they are the only section whose absence a reader could not detect from the
    // others: a file with no macro-opened scope writes one zero. That is the same shape a reader written before
    // version 14 would produce for a summary that has them, which is why the version is what keeps the two apart
    // rather than the count.
    put_u32(&mut out, summary.macro_readings.len() as u32);
    for reading in &summary.macro_readings {
        put_range(&mut out, reading.range);
        put_str(&mut out, &reading.name);
        put_str(&mut out, &reading.body);
        match &reading.opens {
            Some(segments) => {
                put_u8(&mut out, 1);
                put_u32(&mut out, segments.len() as u32);
                for segment in segments {
                    put_str(&mut out, segment);
                }
            }
            None => put_u8(&mut out, 0),
        }
    }

    // **The module reading**, last of all: this file's own module (if any) and the modules it imports — the edge
    // the visibility walk follows beside `#include`. Last because the decoder reads it last, and a field written
    // and read in two different places in the stream is a decoder that reads the next field's bytes. See
    // [`crate::ModuleReading`].
    put_opt_str(&mut out, summary.modules.module.as_deref());
    put_opt_str(&mut out, summary.modules.partition.as_deref());
    put_u8(&mut out, u8::from(summary.modules.is_interface));
    put_u32(
        &mut out,
        summary.modules.private_fragment_start.unwrap_or(u32::MAX),
    );
    put_u32(&mut out, summary.modules.imports.len() as u32);
    for imported in &summary.modules.imports {
        put_str(&mut out, &imported.target);
        put_u8(&mut out, u8::from(imported.is_reexport));
        put_u8(&mut out, u8::from(imported.in_private_fragment));
        put_u32(&mut out, guard_code(imported.guard));
        put_u32(&mut out, imported.at);
    }
    put_u32(&mut out, summary.modules.header_units.len() as u32);
    for unit in &summary.modules.header_units {
        put_path(&mut out, &unit.target);
        put_u8(&mut out, u8::from(unit.is_reexport));
        put_u8(&mut out, u8::from(unit.in_private_fragment));
        put_u32(&mut out, guard_code(unit.guard));
        put_u32(&mut out, unit.at);
    }
    put_u32(&mut out, summary.modules.partitions.len() as u32);
    for unit in &summary.modules.partitions {
        put_path(&mut out, &unit.target);
        put_u8(&mut out, u8::from(unit.is_reexport));
        put_u8(&mut out, u8::from(unit.in_private_fragment));
        put_u32(&mut out, guard_code(unit.guard));
        put_u32(&mut out, unit.at);
    }

    // **The use filter**, after everything else for the same reason the module reading is: a field written and read
    // in two different places in the stream is a decoder that reads the next field's bytes. Raw bytes rather than a
    // length-prefixed blob per bit — the length is the whole of what the reader needs. See
    // [`crate::FileSummary::use_filter`].
    put_u32(&mut out, summary.use_filter.len() as u32);
    out.extend_from_slice(&summary.use_filter);

    put_params_store(&mut out, &summary.parameters);

    out
}

/// Read a summary back, or say why the bytes are not one.
///
/// Every failure is a [`DecodeError`] and not a partially built summary: the contract in the module
/// documentation is that bytes which do not parse are rejected, and the way to keep that contract is to have no
/// path that returns `Ok` with a field left at its default.
/// Write a **translation unit's timeline** as bytes.
///
/// The second format in this module, and it lives here rather than beside its type because the two share the
/// magic number, the codec version and every reader and writer below: two cache files with two private readers is
/// two places for a length to be written one way and read another.
///
/// What is here is the whole walk — every macro fact in translation order with the frame it was written in, and
/// every frame with where it was entered and what it contains — because that is what makes a file's environment
/// answerable without walking anything. `entered` is **not** written: it is the first frame per file, which the
/// frames already say.
///
/// A caller does not encode a timeline it has not validated: see [`crate::index::store`], where the entry carries
/// the closure's content hashes and is refused when one of them moved.
pub fn encode_translation_unit(unit: &TranslationUnit, closure: &[(PathBuf, u64)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(64 + unit.events.len() * 24);

    out.extend_from_slice(MAGIC);
    put_u32(&mut out, CODEC_VERSION);
    put_u32(&mut out, FORMAT_VERSION);
    put_u64(&mut out, READING_FINGERPRINT);
    // **The closure, and the content hash of every file in it.** This is what makes an entry checkable: a decode
    // is only as good as the claim that these files still say what they said, and the caller re-checks that claim
    // against the filesystem — see `crate::tu_cache`. Without it a cache would serve the macros of a header
    // somebody has edited, which is the failure mode clang's dependency scanner removed a shared `FileManager`
    // over.
    put_u32(&mut out, closure.len() as u32);
    for (path, hash) in closure {
        put_path(&mut out, path);
        put_u64(&mut out, *hash);
    }

    put_u32(&mut out, unit.conditional_facts as u32);
    put_u32(&mut out, unit.facts_in_force as u32);

    put_u32(&mut out, unit.frames.len() as u32);
    for frame in &unit.frames {
        put_path(&mut out, &frame.file);
        match frame.parent {
            Some(parent) => {
                put_u8(&mut out, 1);
                put_u32(&mut out, parent);
            }
            None => put_u8(&mut out, 0),
        }
        put_u64(&mut out, frame.from_in_parent as u64);
        put_u32(&mut out, frame.entry_seq);
        put_u32(&mut out, frame.tout);
        put_u8(&mut out, u8::from(frame.visit_once));
    }

    put_u32(&mut out, unit.events.len() as u32);
    for event in &unit.events {
        put_str(&mut out, &event.name);
        // Three states, not two: an `#undef` has no arity, and "nobody said" is not "object-like".
        match event.function_like {
            None => put_u8(&mut out, 0),
            Some(false) => put_u8(&mut out, 1),
            Some(true) => put_u8(&mut out, 2),
        }
        match event.body {
            Some(body) => {
                put_u8(&mut out, 1);
                put_u8(&mut out, macro_body_code(body));
            }
            None => put_u8(&mut out, 0),
        }
        put_opt_str(&mut out, event.body_text.as_deref());
        put_opt_str(&mut out, event.parameters.as_deref());
        // **Where the replacement list is in the file that wrote it** — a range, not text: it is what makes a
        // definition the decoder rebuilds carry real positions (`MacroDef::written_in`). `None` for an `#undef`
        // and for a `#define` with an empty replacement list, which is the same distinction the text keeps.
        match event.body_range {
            Some(range) => {
                put_u8(&mut out, 1);
                put_u64(&mut out, range.start_offset as u64);
                put_u64(&mut out, range.length as u64);
            }
            None => put_u8(&mut out, 0),
        }
        put_u32(&mut out, event.frame);
        put_u64(&mut out, event.at as u64);
        put_u8(&mut out, u8::from(event.unconditional));
    }

    out
}

/// Read a timeline written by [`encode_translation_unit`].
pub fn decode_translation_unit(
    bytes: &[u8],
) -> Result<(TranslationUnit, Vec<(PathBuf, u64)>), DecodeError> {
    let mut reader = Reader::new(bytes);
    if reader.take(MAGIC.len())? != MAGIC {
        return Err(DecodeError::NotASummary);
    }
    if reader.u32()? != CODEC_VERSION {
        return Err(DecodeError::UnsupportedVersion);
    }
    if reader.u32()? != FORMAT_VERSION {
        return Err(DecodeError::UnsupportedVersion);
    }
    if reader.u64()? != READING_FINGERPRINT {
        return Err(DecodeError::UnsupportedVersion);
    }

    let mut closure = Vec::new();
    for _ in 0..reader.count()? {
        let path = reader.path()?;
        closure.push((path, reader.u64()?));
    }

    let conditional_facts = reader.u32()? as usize;
    let facts_in_force = reader.u32()? as usize;

    let frame_count = reader.count()?;
    let mut frames = Vec::with_capacity(frame_count);
    for _ in 0..frame_count {
        let file = reader.path()?;
        let parent = match reader.u8()? {
            0 => None,
            1 => Some(reader.u32()?),
            _ => return Err(DecodeError::BadDiscriminant),
        };
        frames.push(TuFrame {
            file,
            parent,
            from_in_parent: reader.u64()? as usize,
            entry_seq: reader.u32()?,
            tout: reader.u32()?,
            visit_once: reader.u8()? != 0,
        });
    }

    let event_count = reader.count()?;
    let mut events = Vec::with_capacity(event_count);
    for _ in 0..event_count {
        let name: Arc<str> = Arc::from(reader.string()?);
        let function_like = match reader.u8()? {
            0 => None,
            1 => Some(false),
            2 => Some(true),
            _ => return Err(DecodeError::BadDiscriminant),
        };
        let body = match reader.u8()? {
            0 => None,
            1 => Some(macro_body_from(reader.u8()?)?),
            _ => return Err(DecodeError::BadDiscriminant),
        };
        let body_text = reader.optional_string()?.map(Arc::from);
        let parameters = reader.optional_string()?.map(Arc::from);
        let body_range = match reader.u8()? {
            0 => None,
            1 => Some(SourceRange::new(
                reader.u64()? as usize,
                reader.u64()? as usize,
            )),
            _ => return Err(DecodeError::BadDiscriminant),
        };
        let frame = reader.u32()?;
        let at = reader.u64()? as usize;
        let unconditional = match reader.u8()? {
            0 => false,
            1 => true,
            _ => return Err(DecodeError::BadDiscriminant),
        };

        // A frame id is an index into `frames`, and an event that names one that is not there is a corrupt file
        // rather than an event to be dropped: every later view of this unit would index out of bounds.
        if frame as usize >= frames.len() {
            return Err(DecodeError::BadDiscriminant);
        }

        events.push(TuEvent {
            name,
            function_like,
            body,
            body_text,
            parameters,
            body_range,
            frame,
            at,
            unconditional,
        });
    }

    if !reader.is_empty() {
        return Err(DecodeError::TrailingBytes);
    }

    Ok((
        TranslationUnit::from_parts(events, frames, conditional_facts, facts_in_force),
        closure,
    ))
}
/// Could **this binary** serve the summary whose first bytes are `header`? — the question a cache sweep asks of a
/// file it will not otherwise read.
///
/// The header is the magic, the two version numbers, and the key; a file written by another decoder, another
/// producer or another reader (`READING_FINGERPRINT`) can never be served, because the key it would be looked up
/// under is computed from the same numbers and cannot equal it. Such a file is not a stale answer waiting to be
/// caught — it is unreachable, which is the definition of garbage.
pub fn is_servable(header: &[u8]) -> bool {
    let mut reader = Reader::new(header);

    let Ok(magic) = reader.take(MAGIC.len()) else {
        return false;
    };
    if magic != MAGIC {
        return false;
    }

    matches!(
        (reader.u32(), reader.u32(), reader.u64(), reader.u64(), reader.u64()),
        (Ok(codec), Ok(format), Ok(_), Ok(_), Ok(fingerprint))
            if codec == CODEC_VERSION
                && format == FORMAT_VERSION
                && fingerprint == READING_FINGERPRINT
    )
}

/// How many bytes at the start of a summary file [`is_servable`] needs.
pub const HEADER_LENGTH: usize = 8 + 4 + 4 + 8 + 8 + 8 + 8;

pub fn decode(bytes: &[u8]) -> Result<FileSummary, DecodeError> {
    let mut reader = Reader::new(bytes);

    if reader.take(MAGIC.len())? != MAGIC {
        return Err(DecodeError::NotASummary);
    }
    if reader.u32()? != CODEC_VERSION {
        return Err(DecodeError::UnsupportedVersion);
    }

    let key = SummaryKey {
        format_version: reader.u32()?,
        content_hash: reader.u64()?,
        context_hash: reader.u64()?,
        // The environment the reading was taken under — see [`SummaryKey::env_hash`]. Zero for the first pass.
        env_hash: reader.u64()?,
        // Written and read back like the rest of the key, because a decoder can be handed a file it did not choose
        // — see `CODEC_VERSION`'s note on the header. The number itself is a property of the *binary*, so a
        // mismatch is a failed read rather than a value to keep: a summary produced by a different reader must not
        // be served, and the key comparison in `store` is what rejects it.
        reading_fingerprint: reader.u64()?,
    };
    let path = reader.path()?;

    let mut declarations: Vec<DeclFact> = Vec::new();
    for _ in 0..reader.count()? {
        declarations.push(get_declaration(&mut reader)?);
    }

    let mut macros: Vec<MacroFact> = Vec::new();
    for _ in 0..reader.count()? {
        macros.push(get_macro(&mut reader)?);
    }

    let mut includes = Vec::new();
    for _ in 0..reader.count()? {
        let form = include_form_from(reader.u8()?)?;
        let spelling = reader.string()?;
        let is_next = match reader.u8()? {
            0 => false,
            1 => true,
            _ => return Err(DecodeError::BadDiscriminant),
        };
        let resolved = match reader.u8()? {
            0 => None,
            1 => Some(reader.path()?),
            _ => return Err(DecodeError::BadDiscriminant),
        };
        includes.push(IncludeFact {
            form,
            spelling: spelling.into(),
            resolved,
            is_next,
            range: reader.range()?,
            guard: guard_from(reader.u32()?)?,
        });
    }

    let mut guards = SummaryGuards::default();
    for _ in 0..reader.count()? {
        guards.regions.push(reader.range()?);
    }

    for _ in 0..reader.count()? {
        let mut branches = Vec::new();
        for _ in 0..reader.count()? {
            branches.push(GuardBranch {
                kind: conditional_kind_from(reader.u8()?)?,
                condition: reader.optional_string()?.map(Box::from),
                body: reader.range()?,
                range: reader.range()?,
            });
        }

        guards.conditionals.push(ConditionalRegion {
            branches,
            parent: match reader.u32()? {
                u32::MAX => None,
                parent => Some(parent),
            },
            // Empty: this is read back from bytes, and a decoded branch list is built on first use — a region
            // nobody asks about should cost nothing to have decoded.
            decoded: std::sync::OnceLock::new(),
        });
    }

    guards.own_guard = match reader.u32()? {
        u32::MAX => None,
        region => Some(region),
    };
    guards.visit_once = reader.u8()? != 0;

    let mut macro_readings = Vec::new();
    for _ in 0..reader.count()? {
        let range = reader.range()?;
        let name = reader.string()?;
        let body = reader.string()?;
        let opens = match reader.u8()? {
            0 => None,
            1 => {
                let mut segments = Vec::new();
                for _ in 0..reader.count()? {
                    segments.push(reader.string()?);
                }
                Some(segments)
            }
            _ => return Err(DecodeError::BadDiscriminant),
        };

        macro_readings.push(MacroScopeReading {
            range,
            name: name.into(),
            body: body.into(),
            opens: opens.map(|segments| segments.into_iter().map(Into::into).collect()),
        });
    }

    // **The module reading, last of all**: the newest field, and the one record an entry written before it existed
    // cannot carry — which is what `CODEC_VERSION` is for.
    let modules = ModuleReading {
        module: reader.optional_string()?.map(Box::from),
        partition: reader.optional_string()?.map(Box::from),
        is_interface: reader.u8()? != 0,
        private_fragment_start: match reader.u32()? {
            u32::MAX => None,
            start => Some(start),
        },
        imports: {
            let mut imports = Vec::new();
            for _ in 0..reader.count()? {
                let target = Box::from(reader.string()?.as_str());
                let is_reexport = reader.u8()? != 0;
                let in_private_fragment = reader.u8()? != 0;
                let guard = guard_from(reader.u32()?)?;
                let at = reader.u32()?;
                imports.push(
                    ModuleDependency::new(target, is_reexport)
                        .with_private_fragment(in_private_fragment)
                        .with_condition(guard, at as usize),
                );
            }
            imports
        },
        header_units: {
            let mut units = Vec::new();
            for _ in 0..reader.count()? {
                let target = reader.path()?;
                let is_reexport = reader.u8()? != 0;
                let in_private_fragment = reader.u8()? != 0;
                let guard = guard_from(reader.u32()?)?;
                let at = reader.u32()?;
                units.push(
                    ModuleDependency::new(target, is_reexport)
                        .with_private_fragment(in_private_fragment)
                        .with_condition(guard, at as usize),
                );
            }
            units
        },
        partitions: {
            let mut units = Vec::new();
            for _ in 0..reader.count()? {
                let target = reader.path()?;
                let is_reexport = reader.u8()? != 0;
                let in_private_fragment = reader.u8()? != 0;
                let guard = guard_from(reader.u32()?)?;
                let at = reader.u32()?;
                units.push(
                    ModuleDependency::new(target, is_reexport)
                        .with_private_fragment(in_private_fragment)
                        .with_condition(guard, at as usize),
                );
            }
            units
        },
    };

    // **The use filter**, last in and last out. Empty is a valid reading and means "ask the file" — see
    // [`crate::FileSummary::use_filter`].
    let use_filter = {
        let length = reader.count()?;
        let mut bytes = Vec::with_capacity(length.min(64 * 1024));
        for _ in 0..length {
            bytes.push(reader.u8()?);
        }
        bytes
    };

    let parameters = get_params_store(&mut reader)?;

    // Trailing bytes mean the file was written by something this decoder does not agree with — a newer producer,
    // or two records where one was expected. Ignoring them would be accepting a file whose *content* is not what
    // its own encoding says, which is the one thing a cache must not do.
    if !reader.is_empty() {
        return Err(DecodeError::TrailingBytes);
    }

    Ok(FileSummary {
        path,
        key,
        declarations,
        parameters,
        macros,
        includes,
        guards,
        macro_readings,
        use_filter,
        modules,
    })
}

/// Why a byte stream is not a summary.
///
/// A vocabulary rather than a string, because a caller has a decision to make about each: a truncated file and a
/// file from another producer are both "rebuild it", while `NotASummary` may mean the path was wrong and the
/// caller is reading something it should not touch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    /// The file does not begin with the format's magic number.
    NotASummary,
    /// The byte format is not [`CODEC_VERSION`].
    UnsupportedVersion,
    /// The bytes end in the middle of a value.
    Truncated,
    /// A length prefix or count is larger than the rest of the file could hold.
    Implausible,
    /// A field that is one of a small set held a value outside it.
    BadDiscriminant,
    /// Bytes remained after the last field.
    TrailingBytes,
    /// A type was nested deeper than the decoder is willing to recurse.
    TooDeep,
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let text = match self {
            DecodeError::NotASummary => "not a summary file",
            DecodeError::UnsupportedVersion => "summary written by another format version",
            DecodeError::Truncated => "summary is truncated",
            DecodeError::Implausible => "summary declares more data than it contains",
            DecodeError::BadDiscriminant => "summary holds a value outside its vocabulary",
            DecodeError::TrailingBytes => "summary has bytes left over",
            DecodeError::TooDeep => "summary holds a type nested too deeply",
        };
        f.write_str(text)
    }
}

impl std::error::Error for DecodeError {}

// ---------------------------------------------------------------------------------------------
// Reading
// ---------------------------------------------------------------------------------------------

/// A cursor over the bytes, which is the whole of the decoder's state.
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Reader { bytes, at: 0 }
    }

    fn is_empty(&self) -> bool {
        self.at >= self.bytes.len()
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.at.checked_add(count).ok_or(DecodeError::Implausible)?;
        let slice = self.bytes.get(self.at..end).ok_or(DecodeError::Truncated)?;
        self.at = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, DecodeError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, DecodeError> {
        let bytes = self.take(8)?;
        Ok(u64::from_le_bytes([
            bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        ]))
    }

    /// A count, rejected when it could not possibly be satisfied by the bytes that are left.
    ///
    /// The check is what keeps a corrupt length from making the decoder allocate: a `u32` read out of the middle
    /// of a string can be four billion, and a `Vec::with_capacity` on it is a denial of service in an editor. Every
    /// record is at least one byte, so a count larger than the remaining length is a fact about the file rather
    /// than a guess about it.
    fn count(&mut self) -> Result<usize, DecodeError> {
        let count = self.u32()? as usize;
        if count > self.bytes.len() - self.at {
            return Err(DecodeError::Implausible);
        }
        Ok(count)
    }

    fn string(&mut self) -> Result<String, DecodeError> {
        let length = self.count()?;
        let bytes = self.take(length)?;
        String::from_utf8(bytes.to_vec()).map_err(|_| DecodeError::BadDiscriminant)
    }

    fn optional_string(&mut self) -> Result<Option<String>, DecodeError> {
        match self.u8()? {
            0 => Ok(None),
            1 => self.string().map(Some),
            _ => Err(DecodeError::BadDiscriminant),
        }
    }

    /// A path, as the bytes it was written with.
    ///
    /// Written as raw bytes rather than as a string because a path is not required to be UTF-8 and round-tripping
    /// it through a `String` would rename a file the user has. On the platforms this runs on the conversion is
    /// lossless for every path that exists.
    fn path(&mut self) -> Result<PathBuf, DecodeError> {
        let length = self.count()?;
        let bytes = self.take(length)?;
        Ok(path_from_bytes(bytes))
    }

    fn range(&mut self) -> Result<SourceRange, DecodeError> {
        let start = self.u64()? as usize;
        let length = self.u64()? as usize;
        Ok(SourceRange::new(start, length))
    }
}

/// A path from its raw bytes.
#[cfg(unix)]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

/// A path from its raw bytes.
///
/// On Windows a path is UTF-16, so the bytes written are the UTF-8 of its lossy spelling — which round-trips
/// exactly for every path a user can type and for everything a Rust program produces from a `&str`. A path that
/// is genuinely not representable is stored as the replacement-character spelling, which is a wrong path rather
/// than a missing one; the alternative is a `Result` on every path read for a case that cannot arise from this
/// crate's own writers.
#[cfg(not(unix))]
fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

// ---------------------------------------------------------------------------------------------
// Writing
// ---------------------------------------------------------------------------------------------

fn put_u8(out: &mut Vec<u8>, value: u8) {
    out.push(value);
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, value: &str) {
    put_u32(out, value.len() as u32);
    out.extend_from_slice(value.as_bytes());
}

/// **The byte a C record tag is written as** — an explicit number, like every other discriminant in this codec, so
/// that a reordered enum cannot silently change the record's meaning.
fn encoded_record_tag(tag: RecordTag) -> u8 {
    match tag {
        RecordTag::Struct => 0,
        RecordTag::Union => 1,
    }
}

/// The tag a byte names, or `None` for a value this build never wrote.
fn decoded_record_tag(byte: u8) -> Option<RecordTag> {
    match byte {
        0 => Some(RecordTag::Struct),
        1 => Some(RecordTag::Union),
        _ => None,
    }
}

/// **The byte a primary type is written as** — explicit, like every other discriminant here, so a reordered enum
/// cannot silently change a record's meaning.
fn encoded_primary(primary: PrimaryType) -> u8 {
    match primary {
        PrimaryType::Void => 0,
        PrimaryType::Bool => 1,
        PrimaryType::Char => 2,
        PrimaryType::SignedChar => 3,
        PrimaryType::UnsignedChar => 4,
        PrimaryType::Short => 5,
        PrimaryType::UnsignedShort => 6,
        PrimaryType::Int => 7,
        PrimaryType::UnsignedInt => 8,
        PrimaryType::Long => 9,
        PrimaryType::UnsignedLong => 10,
        PrimaryType::LongLong => 11,
        PrimaryType::UnsignedLongLong => 12,
        PrimaryType::Float => 13,
        PrimaryType::Double => 14,
        PrimaryType::LongDouble => 15,
        PrimaryType::WChar => 16,
        PrimaryType::Char8 => 17,
        PrimaryType::Char16 => 18,
        PrimaryType::Char32 => 19,
        PrimaryType::Auto => 20,
        PrimaryType::DecltypeAuto => 21,
        PrimaryType::Int128 => 22,
        PrimaryType::UnsignedInt128 => 23,
        PrimaryType::Float16 => 24,
        PrimaryType::Float32 => 25,
        PrimaryType::Float64 => 26,
        PrimaryType::Float128 => 27,
        PrimaryType::BFloat16 => 28,
    }
}

/// The primary a byte names, or `None` for a value this build never wrote.
fn decoded_primary(byte: u8) -> Option<PrimaryType> {
    Some(match byte {
        0 => PrimaryType::Void,
        1 => PrimaryType::Bool,
        2 => PrimaryType::Char,
        3 => PrimaryType::SignedChar,
        4 => PrimaryType::UnsignedChar,
        5 => PrimaryType::Short,
        6 => PrimaryType::UnsignedShort,
        7 => PrimaryType::Int,
        8 => PrimaryType::UnsignedInt,
        9 => PrimaryType::Long,
        10 => PrimaryType::UnsignedLong,
        11 => PrimaryType::LongLong,
        12 => PrimaryType::UnsignedLongLong,
        13 => PrimaryType::Float,
        14 => PrimaryType::Double,
        15 => PrimaryType::LongDouble,
        16 => PrimaryType::WChar,
        17 => PrimaryType::Char8,
        18 => PrimaryType::Char16,
        19 => PrimaryType::Char32,
        20 => PrimaryType::Auto,
        21 => PrimaryType::DecltypeAuto,
        22 => PrimaryType::Int128,
        23 => PrimaryType::UnsignedInt128,
        24 => PrimaryType::Float16,
        25 => PrimaryType::Float32,
        26 => PrimaryType::Float64,
        27 => PrimaryType::Float128,
        28 => PrimaryType::BFloat16,
        _ => return None,
    })
}

/// **A `DeclaredType` as bytes.** `0` alone is "no type"; every other record begins with
/// [`ENCODED_COMPUTED_TYPE`] and then the type itself.
fn put_declared_type(out: &mut Vec<u8>, value: &DeclaredType) {
    match value.computed() {
        None => put_u8(out, 0),
        Some(computed) => {
            put_u8(out, ENCODED_COMPUTED_TYPE);
            put_computed_type(out, computed);
        }
    }
}

/// Read one [`DeclaredType`], the reader half of [`put_declared_type`].
fn get_declared_type(reader: &mut Reader<'_>) -> Result<DeclaredType, DecodeError> {
    match reader.u8()? {
        0 => Ok(DeclaredType::None),
        ENCODED_COMPUTED_TYPE => Ok(DeclaredType::Computed(Arc::new(get_computed_type(
            reader, 0,
        )?))),
        _ => Err(DecodeError::BadDiscriminant),
    }
}

/// **One `ComputedType`, written as a tagged tree.** The value is self-contained: names travel as strings and
/// children follow their parent, so no table, id or source spelling accompanies it.
///
/// Tags are explicit numbers for the same reason the other discriminants are, and the grammar is versioned by
/// [`ENCODED_COMPUTED_TYPE`] at the enclosing record.
fn put_computed_type(out: &mut Vec<u8>, value: &ComputedType) {
    match value {
        ComputedType::Primary(primary) => {
            put_u8(out, 0);
            put_u8(out, encoded_primary(*primary));
        }
        ComputedType::Named(name) => {
            put_u8(out, 1);
            put_str(out, name);
        }
        ComputedType::Generic(generic) => {
            put_u8(out, 2);
            put_str(out, &generic.name);
            put_u32(out, generic.arguments.len() as u32);
            for argument in &generic.arguments {
                put_computed_type(out, argument);
            }
        }
        ComputedType::TemplateParameter(name) => {
            put_u8(out, 3);
            put_str(out, name);
        }
        ComputedType::ElaboratedRecord { tag, of } => {
            put_u8(out, 4);
            put_u8(out, encoded_record_tag(*tag));
            put_computed_type(out, of);
        }
        ComputedType::Pointer(to) => {
            put_u8(out, 5);
            put_computed_type(out, to);
        }
        ComputedType::Reference { to, rvalue } => {
            put_u8(out, 6);
            put_computed_type(out, to);
            put_u8(out, u8::from(*rvalue));
        }
        ComputedType::Array { of, extent } => {
            put_u8(out, 7);
            put_computed_type(out, of);
            // **The dimension is part of the grammar** — a name is a value the record carries, not a spelling a
            // consumer has to find again. `0`/`1` were the pre-name tags and keep their meaning.
            match extent {
                ArrayExtent::Unspecified => put_u8(out, 0),
                ArrayExtent::Literal(extent) => {
                    put_u8(out, 1);
                    put_u64(out, *extent);
                }
                ArrayExtent::Written(written) => {
                    put_u8(out, 2);
                    put_str(out, written);
                }
            }
        }
        ComputedType::Function(function) => {
            put_u8(out, 8);
            put_computed_type(out, &function.returns);
            put_u32(out, function.parameters.len() as u32);
            for parameter in &function.parameters {
                put_computed_type(out, parameter);
            }
        }
        ComputedType::Pack(of) => {
            put_u8(out, 9);
            put_computed_type(out, of);
        }
        ComputedType::Qualified(qualified) => {
            put_u8(out, 10);
            put_computed_type(out, &qualified.of);
            put_u8(out, u8::from(qualified.is_const));
            put_u8(out, u8::from(qualified.is_volatile));
        }
        ComputedType::Value(written) => {
            put_u8(out, 11);
            put_str(out, written);
        }
    }
}

/// The deepest a decoded type may nest. A type is a tree read from one source declaration, so this is bounded by
/// the program that produced it; the limit keeps corrupt bytes from recursing the decoder into a stack overflow.
///
/// **8192, not 64.** libstdc++'s `<ranges>` writes a legitimate `ComputedType` deeper than 64, and its `<complex>`
/// one deeper than 2048 — their summaries failed to decode, which discarded the std translation unit's stored facts
/// on every start (65 s to read it again). The limit is a stack-overflow guard, not a claim about what a header may
/// write. The failure is now a distinct [`DecodeError::TooDeep`] rather than a misleading length error.
const MAX_ENCODED_TYPE_DEPTH: u32 = 8192;

/// Read one `ComputedType` written by [`put_computed_type`].
fn get_computed_type(reader: &mut Reader<'_>, depth: u32) -> Result<ComputedType, DecodeError> {
    if depth >= MAX_ENCODED_TYPE_DEPTH {
        return Err(DecodeError::TooDeep);
    }
    Ok(match reader.u8()? {
        0 => ComputedType::Primary(
            decoded_primary(reader.u8()?).ok_or(DecodeError::BadDiscriminant)?,
        ),
        1 => ComputedType::Named(SmolStr::from(reader.string()?)),
        2 => {
            let name = SmolStr::from(reader.string()?);
            let count = reader.count()?;
            let mut arguments = Vec::with_capacity(count.min(64 * 1024));
            for _ in 0..count {
                arguments.push(get_computed_type(reader, depth + 1)?);
            }
            ComputedType::named(name, arguments)
        }
        3 => ComputedType::TemplateParameter(SmolStr::from(reader.string()?)),
        4 => ComputedType::ElaboratedRecord {
            tag: decoded_record_tag(reader.u8()?).ok_or(DecodeError::BadDiscriminant)?,
            of: Arc::new(get_computed_type(reader, depth + 1)?),
        },
        5 => ComputedType::Pointer(Arc::new(get_computed_type(reader, depth + 1)?)),
        6 => ComputedType::Reference {
            to: Arc::new(get_computed_type(reader, depth + 1)?),
            rvalue: reader.u8()? != 0,
        },
        7 => {
            let of = Arc::new(get_computed_type(reader, depth + 1)?);
            let extent = match reader.u8()? {
                0 => ArrayExtent::Unspecified,
                1 => ArrayExtent::Literal(reader.u64()?),
                2 => ArrayExtent::written(reader.string()?),
                _ => return Err(DecodeError::BadDiscriminant),
            };
            ComputedType::Array { of, extent }
        }
        8 => {
            let returns = Arc::new(get_computed_type(reader, depth + 1)?);
            let count = reader.count()?;
            let mut parameters = Vec::with_capacity(count.min(64 * 1024));
            for _ in 0..count {
                parameters.push(get_computed_type(reader, depth + 1)?);
            }
            ComputedType::Function(Arc::new(FunctionType {
                returns,
                parameters: parameters.into_boxed_slice(),
            }))
        }
        9 => ComputedType::Pack(Arc::new(get_computed_type(reader, depth + 1)?)),
        10 => ComputedType::Qualified(Arc::new(QualifiedType {
            of: Arc::new(get_computed_type(reader, depth + 1)?),
            is_const: reader.u8()? != 0,
            is_volatile: reader.u8()? != 0,
        })),
        11 => ComputedType::Value(Box::new(SmolStr::from(reader.string()?))),
        _ => return Err(DecodeError::BadDiscriminant),
    })
}

fn put_parameter_facts(out: &mut Vec<u8>, facts: &[index::params::ParameterFact]) {
    put_u32(out, facts.len() as u32);
    for fact in facts {
        put_opt_str(out, fact.name.as_deref());
        let (kind, start, end) = fact.declaration.to_raw_parts();
        put_u32(out, u32::from(kind));
        put_u32(out, start);
        put_u32(out, end);
        match fact.default_value {
            Some(default) => {
                let (kind, start, end) = default.to_raw_parts();
                put_u8(out, 1);
                put_u32(out, u32::from(kind));
                put_u32(out, start);
                put_u32(out, end);
            }
            None => put_u8(out, 0),
        }
        put_u8(out, u8::from(fact.pack));
        // **The type itself**, encoded in the record — a parameter carries the same `DeclaredType` a declaration
        // does, and there is no table beside the record for a handle to name.
        put_declared_type(out, &fact.type_of);
    }
}

fn get_parameter_facts(
    reader: &mut Reader<'_>,
) -> Result<Vec<index::params::ParameterFact>, DecodeError> {
    let count = reader.count()?;
    let mut facts = Vec::with_capacity(count.min(64 * 1024));
    for _ in 0..count {
        let name = reader.optional_string()?.map(SmolStr::from);
        let kind = u16::try_from(reader.u32()?).map_err(|_| DecodeError::BadDiscriminant)?;
        let start = reader.u32()?;
        let end = reader.u32()?;
        let declaration =
            CppSyntaxId::from_raw_parts(kind, start, end).ok_or(DecodeError::BadDiscriminant)?;
        let default_value = match reader.u8()? {
            0 => None,
            1 => {
                let kind =
                    u16::try_from(reader.u32()?).map_err(|_| DecodeError::BadDiscriminant)?;
                let start = reader.u32()?;
                let end = reader.u32()?;
                Some(
                    CppSyntaxId::from_raw_parts(kind, start, end)
                        .ok_or(DecodeError::BadDiscriminant)?,
                )
            }
            _ => return Err(DecodeError::BadDiscriminant),
        };
        let pack = reader.u8()? != 0;
        let type_of = get_declared_type(reader)?;
        facts.push(index::params::ParameterFact {
            name,
            declaration,
            default_value,
            pack,
            type_of,
        });
    }
    Ok(facts)
}

fn put_params_store(out: &mut Vec<u8>, store: &index::params::ParamsStore) {
    put_u32(out, store.entries().len() as u32);
    for facts in store.entries() {
        put_parameter_facts(out, facts);
    }
}

fn get_params_store(reader: &mut Reader<'_>) -> Result<index::params::ParamsStore, DecodeError> {
    let count = reader.count()?;
    let mut entries = Vec::with_capacity(count.min(64 * 1024));
    for _ in 0..count {
        entries.push(get_parameter_facts(reader)?.into_boxed_slice());
    }
    Ok(index::params::ParamsStore::from_entries(entries))
}

fn put_opt_str(out: &mut Vec<u8>, value: Option<&str>) {
    match value {
        Some(text) => {
            put_u8(out, 1);
            put_str(out, text);
        }
        None => put_u8(out, 0),
    }
}

fn put_range(out: &mut Vec<u8>, range: SourceRange) {
    put_u64(out, range.start_offset as u64);
    put_u64(out, range.length as u64);
}

/// A path as the bytes it is written with.
#[cfg(unix)]
fn put_path(out: &mut Vec<u8>, path: &std::path::Path) {
    use std::os::unix::ffi::OsStrExt;
    let bytes = path.as_os_str().as_bytes();
    put_u32(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
}

/// A path as the bytes it is written with. See [`path_from_bytes`] for what "its bytes" means on Windows.
#[cfg(not(unix))]
fn put_path(out: &mut Vec<u8>, path: &std::path::Path) {
    put_str(out, &path.to_string_lossy());
}

// ---------------------------------------------------------------------------------------------
// The small vocabularies
//
// Each is written as an explicit number and read back through a checked conversion, rather than as "the enum's
// discriminant". A `#[repr]`-less enum's numbers are the compiler's business, and a format that depends on them
// changes meaning when a variant is inserted in the middle — silently, and only for files written before the
// change.
// ---------------------------------------------------------------------------------------------

fn decl_kind_code(kind: DeclKind) -> u8 {
    match kind {
        DeclKind::Type => 1,
        DeclKind::Function => 2,
        DeclKind::Variable => 3,
        DeclKind::Namespace => 4,
        DeclKind::MacroLike => 5,
        DeclKind::Other => 6,
    }
}

fn decl_kind_from(code: u8) -> Result<DeclKind, DecodeError> {
    Ok(match code {
        1 => DeclKind::Type,
        2 => DeclKind::Function,
        3 => DeclKind::Variable,
        4 => DeclKind::Namespace,
        5 => DeclKind::MacroLike,
        6 => DeclKind::Other,
        _ => return Err(DecodeError::BadDiscriminant),
    })
}

fn macro_kind_code(kind: MacroKind) -> u8 {
    match kind {
        MacroKind::Definition => 1,
        MacroKind::Undefinition => 2,
    }
}

/// Which conditional directive wrote a branch.
///
/// Only the five that can write one, and a value outside them is a failed read rather than a default: a
/// `#define` in this position would mean the encoder and the decoder disagree about what a branch is.
fn conditional_kind_code(kind: DirectiveKind) -> u8 {
    match kind {
        DirectiveKind::If => 1,
        DirectiveKind::Ifdef => 2,
        DirectiveKind::Ifndef => 3,
        DirectiveKind::Elif => 4,
        DirectiveKind::Else => 5,
        // No other kind can reach here — a branch is only ever built from a directive that opens, continues or
        // closes a conditional — and writing a code for one would make the decoder accept a structure the walk
        // cannot produce.
        _ => 0,
    }
}

fn conditional_kind_from(code: u8) -> Result<DirectiveKind, DecodeError> {
    Ok(match code {
        1 => DirectiveKind::If,
        2 => DirectiveKind::Ifdef,
        3 => DirectiveKind::Ifndef,
        4 => DirectiveKind::Elif,
        5 => DirectiveKind::Else,
        _ => return Err(DecodeError::BadDiscriminant),
    })
}

fn macro_kind_from(code: u8) -> Result<MacroKind, DecodeError> {
    Ok(match code {
        1 => MacroKind::Definition,
        2 => MacroKind::Undefinition,
        _ => return Err(DecodeError::BadDiscriminant),
    })
}

fn guard_code(guard: FactGuard) -> u32 {
    match guard {
        FactGuard::Unconditional => u32::MAX,
        FactGuard::Region(index) => index,
    }
}

fn guard_from(code: u32) -> Result<FactGuard, DecodeError> {
    Ok(match code {
        u32::MAX => FactGuard::Unconditional,
        index => FactGuard::Region(index),
    })
}

/// `0` is **no access level**, which is a value rather than a missing one: a namespace's name has none, and a
/// member whose class body the reading could not place has none either — see [`DeclFact::access`].
fn access_code(access: Option<Access>) -> u8 {
    match access {
        None => 0,
        Some(Access::Public) => 1,
        Some(Access::Protected) => 2,
        Some(Access::Private) => 3,
    }
}

fn access_from(code: u8) -> Option<Access> {
    match code {
        1 => Some(Access::Public),
        2 => Some(Access::Protected),
        3 => Some(Access::Private),
        // Anything else — including a byte from a future writer — is "no level recorded", which is a weaker
        // answer rather than a wrong one: nothing is hidden by it.
        _ => None,
    }
}

fn macro_body_code(body: MacroBody) -> u8 {
    match body {
        MacroBody::Specifier => 1,
        MacroBody::Statement => 2,
        MacroBody::Block => 3,
        MacroBody::Expression => 4,
        MacroBody::Type => 5,
        MacroBody::Unknown => 6,
    }
}

fn macro_body_from(code: u8) -> Result<MacroBody, DecodeError> {
    Ok(match code {
        1 => MacroBody::Specifier,
        2 => MacroBody::Statement,
        3 => MacroBody::Block,
        4 => MacroBody::Expression,
        5 => MacroBody::Type,
        6 => MacroBody::Unknown,
        _ => return Err(DecodeError::BadDiscriminant),
    })
}

fn include_form_code(form: IncludeForm) -> u8 {
    match form {
        IncludeForm::Angle => 1,
        IncludeForm::Quote => 2,
        // `#include HEADER`, where the target is a macro. A form of its own rather than a spelling to be guessed:
        // the directive is well formed and its target is simply not a literal, which is what a consumer needs to
        // know before it reports "cannot find header".
        IncludeForm::Macro => 3,
    }
}

fn include_form_from(code: u8) -> Result<IncludeForm, DecodeError> {
    Ok(match code {
        1 => IncludeForm::Angle,
        2 => IncludeForm::Quote,
        3 => IncludeForm::Macro,
        _ => return Err(DecodeError::BadDiscriminant),
    })
}

/// The parser's symbol vocabulary, for a caller that wants to store what a name was found to be.
///
/// Here rather than in the summary, because nothing in a [`FileSummary`] is a resolved kind — the function exists
/// so that a *future* stored field has one obvious place to encode, and so the mapping is written down once. It is
/// deliberately not used by [`encode`]: a field that is not in the format cannot be forgotten by the decoder.
#[allow(dead_code)]
fn symbol_kind_code(kind: SymbolKind) -> u8 {
    match kind {
        SymbolKind::Type => 1,
        SymbolKind::Template => 2,
        SymbolKind::Macro { .. } => 3,
        SymbolKind::Function => 4,
        SymbolKind::Variable => 5,
        SymbolKind::Namespace => 6,
    }
}

#[cfg(test)]
mod tests {
    use crate::index;
    use crate::sema;
    use std::sync::Arc;

    use super::Access;
    use super::ModuleDependency;
    use super::ModuleReading;
    use super::{CODEC_VERSION, DecodeError, MAGIC, decl_kind_code, decode, encode};
    use crate::ConstraintArgument;
    use crate::DeclModifiers;
    use crate::DirectiveKind;
    use crate::cache::SummaryKey;
    use crate::index::types::{ArrayExtent, ComputedType, PrimaryType};
    use crate::preprocess::directive::IncludeForm;
    use crate::summary;
    use crate::summary::DeclaredType;
    use crate::summary::MacroKind;
    use crate::summary::{
        ConditionalRegion, DeclFact, DeclKind, FactGuard, FileSummary, GuardBranch, IncludeFact,
        MacroFact, MacroScopeReading, SummaryGuards,
    };
    use cpp_parser::{MacroBody, SourceRange};
    use smol_str::SmolStr;

    fn range(start: usize, length: usize) -> SourceRange {
        SourceRange::new(start, length)
    }

    /// One lowered type, as the value a fact carries.
    fn computed(value: ComputedType) -> DeclaredType {
        DeclaredType::Computed(Arc::new(value))
    }

    /// A summary that uses every field, so that a round trip covers the whole format rather than a sample of it.
    fn every_field() -> FileSummary {
        FileSummary {
            path: std::path::PathBuf::from("/project/src/widget.cpp"),
            key: SummaryKey::new(0x1111_2222_3333_4444, 0xaaaa_bbbb_cccc_dddd),
            // **Both ends of the filter's range**, so that the round trip covers an empty one (which means "ask the
            // file") and a populated one (which is allowed to say no). A field tested at one size is a field whose
            // other size is untested, and the empty case is the one every summary written before this field has.
            use_filter: vec![0x00, 0xff, 0x55, 0xaa, 0x01, 0x80],
            parameters: index::params::ParamsStore::default(),
            declarations: vec![
                DeclFact {
                    // **The flag at `true`**, on this of the three declarations, so the byte is covered at both ends — the
                    // two others say `false`. What the fixture's fact *is* is not a claim: it exists to exercise the format.
                    enumerator: true,
                    frees: 0,
                    name: "Widget".into(),
                    scope: None,
                    kind: DeclKind::Type,
                    modifiers: DeclModifiers::default(),
                    // A class declares no type in `type_of`'s sense, so the `None` branch is covered here.
                    type_of: DeclaredType::None,
                    // A class returns nothing either, so `None` — and the second fact below covers the other value.
                    returns: DeclaredType::None,
                    parameters: index::params::ParamsId::NONE,
                    // **The list-level `...` at `true`**, so the byte is covered at both ends — the two facts below
                    // say `false`. Like `enumerator`, what this fixture's fact *is* is not a claim: it exists to
                    // exercise the format.
                    variadic_parameters: true,
                    // A member of a class, with the level its class body gave it — the one field a completion
                    // filters on, so the round trip has to carry a *some* as well as the `None`s below.
                    access: Some(Access::Protected),
                    // Exported, which is the other half of what a consumer may show: a fact from a module interface
                    // unit that an importer can name.
                    exported: true,
                    // A round trip that always wrote one value would not notice a decoder that dropped the byte.
                    definition: true,
                    range: range(10, 20),
                    name_range: range(17, 6),
                    // Both flags' `true` branch here, and the other facts below cover `false` — a round trip that
                    // only ever wrote one value of a `u8` flag would not notice a decoder that dropped it.
                    local: true,
                    clean: false,
                    split_by_a_directive: false,
                    guard: FactGuard::Unconditional,
                    // **The rare half, every field filled at one end or the other** — see [`DeclFact::detail`].
                    detail: summary::DeclDetail::in_a_box(summary::DeclDetail {
                        // This declaration has an annotation and the two after it have none, which is what the
                        // presence byte distinguishes.
                        reflection: Some(summary::ReflectionFact {
                            macro_name: "UCLASS".into(),
                            specifiers: vec![
                                "Blueprintable".into(),
                                "Category = \"UI\"".into(),
                                "meta=(DisplayName=\"W\", ToolTip=\"a, b\")".into(),
                            ],
                        }),
                        returns_in_the_class: None,
                        // A base list, so that branch of the format is covered too: two bases, one qualified.
                        bases: vec!["Base".into(), "ns::Other".into()],
                        // And a parameter list, which is the other list-shaped field: a class template's parameter
                        // names, in the order the declaration wrote them.
                        parameters: vec!["_Ty".into(), "_Alloc".into()],
                        // The constraint in front of each parameter — empty here, and carried by the round trip.
                        constraints: vec![SmolStr::default(), "Integral".into()],
                        // **The same constraints structurally**, in the same slots: the second parameter's concept
                        // carries **one argument of each kind**, so the round trip exercises a nested type value, a
                        // value's text, and the tag that tells them apart. The first slot is `None`, the shape an
                        // unconstrained parameter has.
                        constraint_facts: vec![
                            None,
                            Some(summary::ConstraintFact {
                                concept: "same_as".into(),
                                arguments: vec![
                                    ConstraintArgument::Type(ComputedType::named(
                                        "std::vector",
                                        vec![ComputedType::Primary(PrimaryType::Int)],
                                    )),
                                    ConstraintArgument::Value("42".into()),
                                ]
                                .into_boxed_slice(),
                            }),
                        ],
                        // A clause is the declaration's text, and this literal is a fixture with no text to read.
                        requires_clause: None,
                        parameter_defaults: Vec::new(),
                        // **A pattern**, so the round trip carries one: the field a member lookup uses to tell a
                        // partial specialization from its primary template. `None` is covered by the facts below.
                        pattern: Some("Widget<_Ty, _Alloc>".into()),
                        parameter_list: Some("(int, int)".into()),
                        // The `Some` branch, which is the one only a **local** ever has — see
                        // [`DeclFact::in_namespace`]. The two facts below cover `None`.
                        in_namespace: Some("std::ranges".into()),
                        using_target: Some("std::vector".into()),
                    }),
                },
                DeclFact {
                    enumerator: false,
                    frees: 0,
                    name: "make".into(),
                    scope: Some("ns::Widget".into()),
                    kind: DeclKind::Function,
                    modifiers: DeclModifiers::default(),
                    // A function declares no `type_of` — the name has no type — and its `returns` is what a *call*
                    // has. Both halves of that distinction are in this fixture on purpose.
                    type_of: DeclaredType::None,
                    // A value that is not a primary, so the round trip covers a tree rather than one tag.
                    returns: computed(ComputedType::named(
                        "std::pair",
                        vec![
                            ComputedType::Primary(PrimaryType::Int),
                            ComputedType::Primary(PrimaryType::Int),
                        ],
                    )),
                    parameters: index::params::ParamsId::NONE,
                    // The `false` side of the list-level `...`, which the class above covers the other way round.
                    variadic_parameters: false,
                    // No access level — a free function is not a member — and not exported: the `false` side of
                    // both fields, which the class above covers the other way round.
                    access: None,
                    exported: false,
                    // A round trip that always wrote one value would not notice a decoder that dropped the byte.
                    definition: false,
                    range: range(40, 15),
                    name_range: range(48, 6),
                    local: false,
                    clean: true,
                    split_by_a_directive: false,
                    guard: FactGuard::Region(3),
                    // The one rare field this fact *has*: a function with no parameters is written `()`, which is an
                    // answer, and `None` would be "nobody looked".
                    detail: summary::DeclDetail::in_a_box(summary::DeclDetail {
                        parameter_list: Some("()".into()),
                        ..Default::default()
                    }),
                },
                DeclFact {
                    enumerator: false,
                    frees: 0,
                    name: SmolStr::default(),
                    scope: None,
                    kind: DeclKind::Other,
                    modifiers: DeclModifiers::default(),
                    type_of: computed(ComputedType::Qualified(Arc::new(
                        index::types::QualifiedType {
                            of: Arc::new(ComputedType::Pointer(Arc::new(ComputedType::named(
                                "std::vector",
                                vec![
                                    ComputedType::ElaboratedRecord {
                                        tag: sema::types::RecordTag::Union,
                                        of: Arc::new(ComputedType::Named(SmolStr::new("value"))),
                                    },
                                    ComputedType::Array {
                                        of: Arc::new(ComputedType::Primary(PrimaryType::Int)),
                                        extent: ArrayExtent::Literal(4),
                                    },
                                    ComputedType::TemplateParameter(SmolStr::new("T")),
                                ],
                            )))),
                            is_const: true,
                            is_volatile: false,
                        },
                    ))),
                    returns: DeclaredType::None,
                    parameters: index::params::ParamsId::NONE,
                    // The third fact has no list at all, so the flag is `false` — the value a decoded fact from an
                    // older record would have had, which is why the version is what refuses one.
                    variadic_parameters: false,
                    access: None,
                    exported: false,
                    // A round trip that always wrote one value would not notice a decoder that dropped the byte.
                    definition: false,
                    range: range(60, 8),
                    name_range: range(60, 0),
                    local: false,
                    clean: true,
                    split_by_a_directive: false,
                    guard: FactGuard::Unconditional,
                    // **No detail at all**, which is the common case and therefore the one worth carrying: a fact
                    // that needs none of the rare fields pays eight bytes and no allocation.
                    detail: None,
                },
            ],
            macros: vec![MacroFact {
                name: "MY_API".into(),
                kind: MacroKind::Definition,
                function_like: false,
                body: MacroBody::Specifier,
                // A value rather than the common `None`, for the same reason `settles_the_name` is `true` here: a
                // field the encoder dropped and the decoder defaulted would round-trip a *default* and look fine.
                value: Some("1".into()),
                // Set rather than `None`, for the same reason as the two below: an encoder that dropped it and a
                // decoder that defaulted it would round-trip a default and look fine.
                alias: Some("OTHER_API".into()),
                range: range(80, 30),
                // Present rather than `None`, for the same reason: a field the encoder dropped and the
                // decoder defaulted would round-trip a default and look fine.
                body_range: Some(range(95, 12)),
                guard: FactGuard::Region(0),
                settles_the_name: true,
            }],
            includes: vec![
                IncludeFact {
                    form: IncludeForm::Angle,
                    spelling: "vector".into(),
                    resolved: Some(std::path::PathBuf::from("/usr/include/c++/13/vector")),
                    is_next: false,
                    range: range(1, 18),
                    guard: FactGuard::Unconditional,
                },
                IncludeFact {
                    form: IncludeForm::Quote,
                    spelling: "missing.h".into(),
                    resolved: None,
                    // The one field no other part of the crate reads, and `every_field` exists so that the codec is
                    // tested on values a test wrote down rather than on values a round trip happened to produce: a
                    // field the encoder drops and the decoder defaults would round-trip a *default* and look fine.
                    is_next: true,
                    range: range(120, 20),
                    guard: FactGuard::Region(1),
                },
            ],
            guards: SummaryGuards {
                // **Not the default**, for the reason `every_field` exists: the encoder that dropped this field on the
                // way to disk round-tripped a default and looked right. See the note at version 39.
                visit_once: true,
                regions: vec![
                    range(200, 12),
                    range(240, 20),
                    range(260, 9),
                    range(300, 11),
                ],
                conditionals: vec![
                    ConditionalRegion {
                        branches: vec![
                            GuardBranch {
                                kind: DirectiveKind::Ifdef,
                                condition: Some("_WIN32".into()),
                                body: range(216, 20),
                                range: range(200, 12),
                            },
                            GuardBranch {
                                kind: DirectiveKind::Else,
                                condition: None,
                                body: range(252, 0),
                                range: range(240, 20),
                            },
                        ],
                        parent: None,
                        decoded: std::sync::OnceLock::new(),
                    },
                    ConditionalRegion {
                        branches: vec![GuardBranch {
                            kind: DirectiveKind::If,
                            condition: Some("__cplusplus >= 201703L".into()),
                            body: range(275, 20),
                            range: range(260, 9),
                        }],
                        parent: Some(0),
                        decoded: std::sync::OnceLock::new(),
                    },
                ],
                // A file whose first conditional is its guard, so that the field is not the default here either.
                own_guard: Some(0),
            },
            // Both halves of a reading: one that opens a scope (so `opens` is not the default) and one that closes
            // it, because the option is what tells a closer apart from a namespace with no name.
            macro_readings: vec![
                MacroScopeReading {
                    range: range(400, 10),
                    name: "_STD_BEGIN".into(),
                    body: "namespace std {".into(),
                    opens: Some(vec!["std".into()]),
                },
                MacroScopeReading {
                    range: range(500, 8),
                    name: "_STD_END".into(),
                    body: "}".into(),
                    opens: None,
                },
            ],
            // Every field of the module reading set, so that a round trip covers the edge the visibility walk
            // follows rather than only its default: an interface unit that imports two modules, one re-exported,
            // plus a re-exported header unit and a plain partition import.
            modules: ModuleReading {
                module: Some("widget.core".into()),
                partition: Some("detail".into()),
                is_interface: true,
                private_fragment_start: Some(4096),
                imports: vec![
                    ModuleDependency::new("std".into(), false)
                        .with_condition(FactGuard::Region(1), 120),
                    ModuleDependency::new("widget.draw".into(), true)
                        .with_private_fragment(true)
                        .with_condition(FactGuard::Region(2), 4096),
                ],
                header_units: vec![
                    ModuleDependency::new(
                        std::path::PathBuf::from("/usr/include/c++/v1/vector"),
                        true,
                    )
                    .with_condition(FactGuard::Unconditional, 80),
                ],
                partitions: vec![
                    ModuleDependency::new(
                        std::path::PathBuf::from("/p/widget-core-detail.cppm"),
                        false,
                    )
                    .with_condition(FactGuard::Region(3), 500),
                ],
            },
        }
    }

    #[test]
    fn a_summary_with_every_field_round_trips() {
        let original = every_field();
        let bytes = encode(&original);
        let decoded = decode(&bytes).expect("the bytes this module wrote must be readable by it");

        assert_eq!(
            decoded, original,
            "every field survives, including the ones no test above uses"
        );
    }

    #[test]
    fn a_computed_type_is_persisted_as_a_value() {
        // Every `DeclaredType` the fact carries is written into the record, so a decoded fact answers the same
        // type — there is no table to import and no handle to rebind.
        let original = every_field();
        let decoded =
            decode(&encode(&original)).expect("the bytes this module wrote must be readable by it");

        assert_eq!(
            decoded.declarations[1].returns,
            original.declarations[1].returns
        );
        assert_eq!(
            decoded.declarations[2].type_of,
            original.declarations[2].type_of
        );
    }

    /// **Every variant of the type grammar, through the codec.** The fixture above exercises the common shapes; this
    /// one walks the operator forms so that a tag the encoder writes and the decoder drops cannot hide.
    #[test]
    fn every_computed_type_variant_round_trips() {
        let mut original = FileSummary::empty("/p/types.h", SummaryKey::new(0, 0));
        let mut fact = original.declarations.first().cloned().unwrap_or_else(|| {
            // `empty` has no declarations, so build one from the fixture and swap its types.
            let mut fact = every_field().declarations.remove(0);
            fact.type_of = DeclaredType::None;
            fact.returns = DeclaredType::None;
            fact
        });
        let values = [
            ComputedType::Primary(PrimaryType::UnsignedLongLong),
            ComputedType::Named(SmolStr::new("Widget")),
            ComputedType::named("std::vector", vec![ComputedType::Primary(PrimaryType::Int)]),
            ComputedType::TemplateParameter(SmolStr::new("T")),
            ComputedType::ElaboratedRecord {
                tag: sema::types::RecordTag::Struct,
                of: Arc::new(ComputedType::Named(SmolStr::new("point"))),
            },
            ComputedType::Pointer(Arc::new(ComputedType::Primary(PrimaryType::Int))),
            ComputedType::Reference {
                to: Arc::new(ComputedType::Primary(PrimaryType::Double)),
                rvalue: true,
            },
            ComputedType::Array {
                of: Arc::new(ComputedType::Primary(PrimaryType::Char)),
                extent: ArrayExtent::Unspecified,
            },
            // **The named dimension is its own tag**, so a bound that is not a number and one that is absent cannot
            // decode into each other — the defect this version exists to stop.
            ComputedType::Array {
                of: Arc::new(ComputedType::Primary(PrimaryType::Char)),
                extent: ArrayExtent::written("COUNT"),
            },
            ComputedType::Function(Arc::new(index::types::FunctionType {
                returns: Arc::new(ComputedType::Primary(PrimaryType::Void)),
                parameters: vec![ComputedType::Primary(PrimaryType::Int)].into_boxed_slice(),
            })),
            ComputedType::Pack(Arc::new(ComputedType::TemplateParameter(SmolStr::new(
                "Args",
            )))),
            ComputedType::Qualified(Arc::new(index::types::QualifiedType {
                of: Arc::new(ComputedType::Named(SmolStr::new("Widget"))),
                is_const: true,
                is_volatile: true,
            })),
        ];
        for value in values {
            fact.type_of = computed(value.clone());
            fact.returns = DeclaredType::None;
            original.declarations = vec![fact.clone()];
            let decoded = decode(&encode(&original)).expect("a type value round-trips");
            assert_eq!(
                decoded.declarations[0].type_of,
                DeclaredType::Computed(Arc::new(value.clone())),
                "every variant survives: {value:?}"
            );
        }
    }

    #[test]
    fn an_empty_summary_round_trips() {
        let original = FileSummary::empty("/p/empty.h", SummaryKey::new(0, 0));
        let decoded = decode(&encode(&original)).expect("an empty summary is still a summary");

        assert_eq!(decoded, original);
        assert!(decoded.is_empty());
    }

    #[test]
    fn bytes_that_are_not_a_summary_are_rejected() {
        assert_eq!(decode(b"").unwrap_err(), DecodeError::Truncated);
        assert_eq!(
            decode(b"not a summary at all").unwrap_err(),
            DecodeError::NotASummary
        );
    }

    #[test]
    fn a_truncated_summary_is_rejected_rather_than_half_read() {
        // Every prefix of a valid encoding is either a shorter valid summary (if it happens to end on a record
        // boundary) or an error — never a summary with fields quietly missing. What must not happen is a *panic*
        // or a partially filled value, so the property asserted is that each call returns one or the other.
        let bytes = encode(&every_field());

        for cut in 0..bytes.len() {
            // Only reachable on a true record boundary, which for this input is a prefix that happens to end
            // between two records — and a shorter summary must not claim more facts than were written.
            if let Ok(partial) = decode(&bytes[..cut]) {
                assert!(partial.declarations.len() <= 3);
            }
        }
    }

    #[test]
    fn a_future_format_version_is_rejected() {
        let mut bytes = encode(&every_field());

        // The version sits right after the magic, so it can be overwritten without touching anything else.
        let version_at = MAGIC.len();
        bytes[version_at..version_at + 4].copy_from_slice(&(CODEC_VERSION + 1).to_le_bytes());

        assert_eq!(decode(&bytes).unwrap_err(), DecodeError::UnsupportedVersion);
    }

    #[test]
    fn trailing_bytes_are_rejected() {
        let mut bytes = encode(&every_field());
        bytes.push(0);

        assert_eq!(decode(&bytes).unwrap_err(), DecodeError::TrailingBytes);
    }

    #[test]
    fn an_implausible_count_is_rejected_without_allocating() {
        // A count read out of a corrupt file can be four billion. The decoder must notice that the file cannot
        // possibly hold that many records before it reserves room for them.
        let summary = every_field();
        let mut bytes = encode(&summary);

        // Overwrite the declaration count with a number larger than the remaining length.
        let count_at = declaration_count_at(&summary);
        bytes[count_at..count_at + 4].copy_from_slice(&u32::MAX.to_le_bytes());

        assert_eq!(decode(&bytes).unwrap_err(), DecodeError::Implausible);
    }

    #[test]
    fn a_type_deeper_than_sixty_four_nodes_survives_a_round_trip() {
        // libstdc++'s `<ranges>` and `<complex>` write legitimate declaration types deeper than the old 64-node
        // decoder limit. A type one thousand nodes deep is enough to prove the format no longer refuses them.
        let mut summary = every_field();
        let mut type_ = ComputedType::Primary(PrimaryType::Int);
        for _ in 0..1_000 {
            type_ = ComputedType::Pointer(Arc::new(type_));
        }
        summary.declarations[0].type_of = computed(type_);

        let bytes = encode(&summary);
        let decoded = decode(&bytes).expect("a deep but well-formed type decodes");
        assert_eq!(
            decoded.declarations[0].type_of,
            summary.declarations[0].type_of
        );
    }

    #[test]
    fn a_field_outside_its_vocabulary_is_rejected() {
        let summary = every_field();
        let mut bytes = encode(&summary);

        // The first declaration's kind, found by adding up the layout rather than by scanning for a byte that
        // looks like it. The scanning version passed for a while by corrupting a byte inside a hash: it found the
        // first `1` after the magic, which is not a field at all once the header's shape changes.
        let kind_at = first_declaration_kind_at(&summary);
        assert_eq!(bytes[kind_at], decl_kind_code(summary.declarations[0].kind));
        bytes[kind_at] = 99;

        assert_eq!(
            decode(&bytes).unwrap_err(),
            DecodeError::BadDiscriminant,
            "a vocabulary byte outside its vocabulary is a reject, not a default"
        );
    }

    /// The offset of the declaration count in an encoded summary.
    ///
    /// Spelled out from the layout `encode` writes: the magic and version, the key — which is a `u32` and three
    /// `u64`s, the reading fingerprint included — the path, then the count. It assumes the fixture's path is ASCII,
    /// which is what makes the path's byte length its `char` count. Keep it in step with `encode` — a test that
    /// computes an offset has to be told when the layout moves.
    fn declaration_count_at(summary: &FileSummary) -> usize {
        const HEADER: usize = MAGIC.len() + 4 + 4 + 8 + 8 + 8 + 8;

        HEADER + 4 + summary.path.to_string_lossy().len()
    }

    /// The offset of the first declaration's kind byte: past its name and its optional scope.
    fn first_declaration_kind_at(summary: &FileSummary) -> usize {
        let first = &summary.declarations[0];
        let mut at = declaration_count_at(summary) + 4 + 4 + first.name.len();

        at += match &first.scope {
            Some(scope) => 1 + 4 + scope.len(),
            None => 1,
        };

        at
    }
}
/// Write one declaration fact — shared by the summary record and the cooked-reading record.
///
/// **One writer, two records, on purpose.** A cooked reading's declarations are the same `DeclFact`s a summary
/// holds; a second copy of these eighty lines would be a second place to add the next field to, and the failure it
/// would produce is silent — a field written by one record and not the other, decoding as whatever follows it.
fn put_declaration(out: &mut Vec<u8>, fact: &DeclFact) {
    put_str(out, &fact.name);
    put_opt_str(out, fact.scope.as_deref());
    put_u8(out, decl_kind_code(fact.kind));
    // **The two types as values.** Each is a `DeclaredType`: a presence/version byte, then the type itself, or `0`
    // for "no type". There is no type table beside the record and no local handle to rewrite after a decode.
    put_declared_type(out, &fact.type_of);
    put_declared_type(out, &fact.returns);
    put_u32(out, fact.parameters.raw());
    // **The spelling `returns` refused** — see [`DeclFact::returns_in_the_class`]. Written beside it because the two
    // are one answer with two audiences, and a reader that wants the class-aware half must not have to guess.
    put_opt_str(out, fact.returns_in_the_class());
    put_u32(out, fact.bases().len() as u32);
    for base in fact.bases() {
        put_str(out, base);
    }
    put_u32(out, fact.parameters().len() as u32);
    for parameter in fact.parameters() {
        put_str(out, parameter);
    }
    put_u32(out, fact.constraints().len() as u32);
    for constraint in fact.constraints() {
        put_str(out, constraint);
    }
    // **The structured half of those constraints**, in the same parameter order. Each argument is tagged as a
    // [`crate::ConstraintArgument`]: a type is written with the same [`ENCODED_COMPUTED_TYPE`] grammar the
    // declaration's own types use, and a value keeps the text the file wrote — no value is written as a type name,
    // and no spelling is parsed on the way back in.
    put_u32(out, fact.constraint_facts().len() as u32);
    for constraint in fact.constraint_facts() {
        match constraint {
            Some(constraint) => {
                put_u8(out, 1);
                put_str(out, &constraint.concept);
                put_u32(out, constraint.arguments.len() as u32);
                for argument in &constraint.arguments {
                    match argument {
                        ConstraintArgument::Type(argument) => {
                            put_u8(out, CONSTRAINT_ARGUMENT_IS_A_TYPE);
                            put_computed_type(out, argument);
                        }
                        ConstraintArgument::Value(text) => {
                            put_u8(out, CONSTRAINT_ARGUMENT_IS_A_VALUE);
                            put_str(out, text);
                        }
                    }
                }
            }
            None => put_u8(out, 0),
        }
    }
    put_opt_str(out, fact.requires_clause());
    put_u32(out, fact.parameter_defaults().len() as u32);
    for default in fact.parameter_defaults() {
        put_str(out, default);
    }
    put_opt_str(out, fact.parameter_list());
    put_opt_str(out, fact.pattern());
    put_range(out, fact.range);
    put_range(out, fact.name_range);
    put_u8(out, u8::from(fact.local));
    put_opt_str(out, fact.in_namespace());
    put_u8(out, u8::from(fact.clean));
    put_u8(out, u8::from(fact.split_by_a_directive));
    put_u32(out, guard_code(fact.guard));
    put_u8(out, access_code(fact.access));
    put_u8(out, u8::from(fact.exported));
    // **The modifiers**, at the end of the fact so the bytes of an older entry stay readable up to here — the
    // version is what makes the whole entry unreachable, but appending keeps the diff honest.
    put_u32(out, fact.modifiers.bits());
    // And the effects, which are the same kind of answer: what this declaration does, decided once at index time.
    put_u64(out, u64::from(fact.frees));
    // **The reflection annotation**, when there is one: its macro and its specifiers, as the file wrote them. A
    // presence byte first, so the common unannotated declaration costs one byte.
    match &fact.reflection() {
        Some(reflection) => {
            put_u8(out, 1);
            put_str(out, &reflection.macro_name);
            put_u32(out, reflection.specifiers.len() as u32);
            for specifier in &reflection.specifiers {
                put_str(out, specifier);
            }
        }
        None => put_u8(out, 0),
    }
    // **The definition flag**, written last so the record grew at its end: the byte that lets a query prefer
    // `struct _Ty { … };` over an earlier `struct _Ty;` — see [`DeclFact::definition`].
    put_u8(out, u8::from(fact.definition));
    // **And whether this declaration is an enumerator** — the flag whose absence made an anonymous enum's members
    // indistinguishable from variables; see [`DeclFact::enumerator`]. Last for the same reason.
    put_u8(out, u8::from(fact.enumerator));
    // **And whether the parameter list writes `...`** — the list's own token rather than a parameter's pack bit; see
    // [`DeclFact::variadic_parameters`]. Last for the same reason as the two above.
    put_u8(out, u8::from(fact.variadic_parameters));
    // **And the target a using-declaration names**, so an exported using-declaration's target is
    // reachable from the same record. Appended after the flags; the version is what guards it.
    put_opt_str(out, fact.using_target());
}

/// Write one macro fact — see [`put_declaration`] for why this is shared.
fn put_macro(out: &mut Vec<u8>, fact: &MacroFact) {
    put_str(out, &fact.name);
    put_u8(out, macro_kind_code(fact.kind));
    put_u8(out, u8::from(fact.function_like));
    put_u8(out, macro_body_code(fact.body));
    put_opt_str(out, fact.value.as_deref());
    put_opt_str(out, fact.alias.as_deref());
    put_range(out, fact.range);
    match fact.body_range {
        Some(range) => {
            put_u8(out, 1);
            put_range(out, range);
        }
        None => put_u8(out, 0),
    }
    put_u32(out, guard_code(fact.guard));
    put_u8(out, u8::from(fact.settles_the_name));
}

/// Read one declaration fact — the reader half of [`put_declaration`].
fn get_declaration(reader: &mut Reader<'_>) -> Result<DeclFact, DecodeError> {
    // **Read in the order the bytes are written, then assemble** — the rare fields are boxed as a group (see
    // [`DeclFact::detail`]), and a struct literal cannot both stream and gather them.
    let name = SmolStr::from(reader.string()?);
    let scope = reader.optional_string()?.map(SmolStr::from);
    let kind = decl_kind_from(reader.u8()?)?;
    let type_of = get_declared_type(reader)?;
    let returns = get_declared_type(reader)?;
    let parameters_id = index::params::ParamsId::from_raw(reader.u32()?);
    let returns_in_the_class = reader.optional_string()?;
    let bases = get_strings(reader)?;
    let parameters = get_strings(reader)?;
    let constraints = get_strings(reader)?;
    let constraint_count = reader.count()?;
    let mut constraint_facts = Vec::with_capacity(constraint_count.min(1024));
    for _ in 0..constraint_count {
        match reader.u8()? {
            0 => constraint_facts.push(None),
            1 => {
                let concept = SmolStr::from(reader.string()?);
                let count = reader.count()?;
                let mut arguments = Vec::with_capacity(count.min(64 * 1024));
                for _ in 0..count {
                    arguments.push(match reader.u8()? {
                        CONSTRAINT_ARGUMENT_IS_A_TYPE => {
                            ConstraintArgument::Type(get_computed_type(reader, 0)?)
                        }
                        CONSTRAINT_ARGUMENT_IS_A_VALUE => {
                            ConstraintArgument::Value(SmolStr::from(reader.string()?))
                        }
                        _ => return Err(DecodeError::BadDiscriminant),
                    });
                }
                constraint_facts.push(Some(summary::ConstraintFact {
                    concept,
                    arguments: arguments.into_boxed_slice(),
                }));
            }
            _ => return Err(DecodeError::BadDiscriminant),
        }
    }
    let requires_clause = reader.optional_string()?;
    let parameter_defaults = get_strings(reader)?;
    let parameter_list = reader.optional_string()?;
    let pattern = reader.optional_string()?;
    let range = reader.range()?;
    let name_range = reader.range()?;
    let local = reader.u8()? != 0;
    let in_namespace = reader.optional_string()?;
    let clean = reader.u8()? != 0;
    let split_by_a_directive = reader.u8()? != 0;
    let guard = guard_from(reader.u32()?)?;
    let access = access_from(reader.u8()?);
    let exported = reader.u8()? != 0;
    let modifiers = DeclModifiers::from_bits(reader.u32()?);
    let frees = reader.u64()?.try_into().unwrap_or(u16::MAX);
    let reflection = match reader.u8()? {
        0 => None,
        _ => {
            let macro_name = reader.string()?;
            let count = reader.count()?;
            let mut specifiers = Vec::with_capacity(count);
            for _ in 0..count {
                specifiers.push(reader.string()?.into());
            }
            Some(summary::ReflectionFact {
                macro_name: macro_name.into(),
                specifiers,
            })
        }
    };
    let definition = reader.u8()? != 0;
    let enumerator = reader.u8()? != 0;
    // **The parameter list's own `...`** — see [`DeclFact::variadic_parameters`]. Read after the two flags it was
    // written after; an entry from before this version is refused by the header rather than read here.
    let variadic_parameters = reader.u8()? != 0;
    let using_target = reader.optional_string()?;

    Ok(DeclFact {
        enumerator,
        name,
        scope,
        local,
        kind,
        modifiers,
        frees,
        type_of,
        returns,
        parameters: parameters_id,
        variadic_parameters,
        split_by_a_directive,
        range,
        name_range,
        clean,
        guard,
        access,
        exported,
        definition,
        detail: summary::DeclDetail::in_a_box(summary::DeclDetail {
            in_namespace: in_namespace.map(Into::into),
            returns_in_the_class: returns_in_the_class.map(Into::into),
            bases,
            reflection,
            parameters,
            constraints,
            constraint_facts,
            requires_clause: requires_clause.map(Into::into),
            parameter_defaults,
            pattern: pattern.map(Into::into),
            parameter_list: parameter_list.map(Into::into),
            using_target: using_target.map(Into::into),
        }),
    })
}

/// A count-prefixed list of strings — the shape four fields of a declaration share.
fn get_strings(reader: &mut Reader<'_>) -> Result<Vec<SmolStr>, DecodeError> {
    let count = reader.count()?;
    let mut found = Vec::with_capacity(count.min(1024));
    for _ in 0..count {
        found.push(SmolStr::from(reader.string()?));
    }
    Ok(found)
}
/// Read one macro fact — the reader half of [`put_macro`].
fn get_macro(reader: &mut Reader<'_>) -> Result<MacroFact, DecodeError> {
    Ok(MacroFact {
        name: reader.string()?.into(),
        kind: macro_kind_from(reader.u8()?)?,
        function_like: reader.u8()? != 0,
        body: macro_body_from(reader.u8()?)?,
        value: reader.optional_string()?.map(Box::from),
        alias: reader.optional_string()?.map(Box::from),
        range: reader.range()?,
        body_range: match reader.u8()? {
            0 => None,
            1 => Some(reader.range()?),
            _ => return Err(DecodeError::BadDiscriminant),
        },
        guard: guard_from(reader.u32()?)?,
        settles_the_name: reader.u8()? != 0,
    })
}

/// **Read and write a cooked reading** — the L2 record a warm start needs to serve without rebuilding.
///
/// The record is a [`CookedFile`]: the declarations the rendering read as (already mapped back into the file), the
/// macros it was read with, its diagnostics, and how many it could not place. It is what `take_the_stored_refinements`
/// refuses to invent today ("a summary is not a rendering"): a summary alone says what the *file* declares, while a
/// cooked reading says what the *program* declares, and the two differ exactly where refinement matters.
///
/// Its own magic and its own version, because it is a different record from a summary: a decoder handed the wrong
/// one must say so rather than read a declaration count out of a summary's include list. The declarations and macros
/// use the same writers as a summary (§[`put_declaration`]), so a field added to either type is a change in one
/// place — and a version check that rejects every older entry, which a cache is allowed to do.
const COOKED_MAGIC: &[u8; 8] = b"CPPLSCKR";
/// The version of the cooked-reading record. Bumped whenever the bytes of one change; see [`COOKED_MAGIC`].
///
/// 2: the record may carry the rendering it was read from — the per-file cook's, which is what a cook hit needs to
/// answer a `view` without rendering anything. A record without one is what a program read files (it has no
/// per-file spans to keep), and the kind byte says which it is.
///
/// 3: the rendering carries the **inactive regions** — the spans of the branches this configuration does not compile,
/// in file coordinates. They cannot be derived from a rendering after the fact (a rendering has no dead text, and "no
/// token" is indistinguishable from a comment), so a warm start that dropped them would answer "nothing is greyed
/// out" for a file full of dead branches.
///
/// 4: and **how many of those branches were decided by C's undefined-is-zero rule** (`assumed_undefined`). A consumer
/// that paints the spans must not paint a guess, and a warm start that lost the count would paint one silently.
///
/// 5: the **exact subset** of those spans. A file can have nine branches decided by definitions and one decided by an
/// assumption; the count alone can only suppress all ten, while the subset is what a client may paint.
///
/// 6: the reading carries its **local type table**, because a declaration fact's type is now a handle with no
/// spelling beside it (see [`CODEC_VERSION`] 44). A record written before this has strings where this decoder reads
/// the table, so it is refused rather than misread.
///
/// 7: a reading's handles are **store handles** once it has been filed, and the table is rewritten with them (see
/// [`crate::ProjectIndex::insert_cooked`]). A record from the first version of this layout could hold a filed
/// reading's handles beside its pre-filing table — two ID spaces in one record — so it is refused rather than resolved
/// through the wrong nodes. The layout is unchanged; only records this decoder cannot trust are made unreachable.
///
/// 8: the reading carries its **local parameter table**, because `DeclFact::parameters` is now the only stored
/// parameter representation (the build-time copy on `DeclDetail` was deleted). A record written before this has facts
/// whose parameter handles name a table it never wrote, so it is refused rather than resolved through an unrelated
/// arena — the same rule version 6 introduced for types.
///
/// 9: the reading's declaration records gained the parameter list's own `...` byte ([`DeclFact::variadic_parameters`],
/// [`CODEC_VERSION`] 45). A record written before this has no such byte, so it is refused rather than decoded from the
/// bytes that follow it.
///
/// 10: the reading's type table can hold a **C record's tag** (`EncodedTypeKind::ElaboratedRecord`, `CODEC_VERSION`
/// 46). The kind is a new discriminant, so a record written by this build is refused by an older one and an older
/// record — which can only hold the earlier kinds — would still decode; the number moves so that the two record
/// versions stay in step, which is the rule version 6 set for the shared type table.
///
/// 11: the reading's declaration and parameter records carry **`ComputedType` values** rather than type-table
/// handles (`CODEC_VERSION` 47). A record written before this has two `u32` handles where this decoder expects the
/// first type byte, so it is refused rather than misread.
///
/// 12: the reading's declaration records carry their **template-head constraints structurally** (`CODEC_VERSION` 48)
/// — one optional concept name and its type arguments per constrained parameter. A record written before this has
/// the `requires_clause` field where this decoder expects the structured slots, so it is refused rather than
/// misread.
///
/// 13: the reading's declaration records carry an array's **bound structurally** (`CODEC_VERSION` 49, the
/// `ArrayExtent` name tag) — a record written before it has the old presence byte where a named dimension is now a
/// string, so it is refused rather than misread.
///
/// 14: the reading's declaration records carry each template-head constraint argument **as an argument**
/// (`CODEC_VERSION` 50): a tag and the type, or the value's text. A record written before it writes the type grammar
/// tag where this decoder expects the argument tag, and a value argument of that record is a type named `42`, so it
/// is refused rather than decoded into that wrong answer.
///
/// 15: a header's record is cooked with the **including unit's** compilation, not the session's default one. A record
/// written before it carries the rendering a standalone header produced — the guarded declarations missing or greyed —
/// and its key is the same environment, so it would otherwise be served again on the next start.
///
/// 16: the session's configuration carries the compile database, so a file's own `-D` and `-U` reach
/// `CompilerConfig::for_file` and the cook seed. A record written before it was cooked with the project-wide macros.
///
/// 17: the cook seed itself is the file's own compilation, not the session's default table. A record written before
/// it was rendered with the default macros even though the configuration named the right unit.
/// 21: declaration records now carry a using-declaration's target (`CODEC_VERSION` 58).
const COOKED_VERSION: u32 = 21;

/// **The record has its rendering with it** — see [`COOKED_VERSION`].
const COOKED_HAS_A_RENDERING: u8 = 1;

pub fn encode_the_cooked_reading(reading: &CookedFile) -> Vec<u8> {
    encode_the_cooked_record(reading, None)
}

/// **One file's cook, as bytes** — the facts, and optionally the rendering they were read from.
///
/// The rendering is what makes a *hit* answerable: `Session::view` answers from a rendering, so a record without one
/// leaves the file "read" in the index and unavailable to every query that needs the tree. A per-file cook has the
/// rendering in hand and writes it; a program read produces facts per file but no per-file spans, and writes the
/// facts alone.
pub fn encode_the_cooked_record(
    reading: &CookedFile,
    rendered: Option<&preprocess::cooked::RenderedCooked>,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(256 + reading.declarations.len() * 48);
    out.extend_from_slice(COOKED_MAGIC);
    put_u32(&mut out, COOKED_VERSION);
    put_u8(
        &mut out,
        if rendered.is_some() {
            COOKED_HAS_A_RENDERING
        } else {
            0
        },
    );
    put_cooked_body(&mut out, reading);
    if let Some(rendered) = rendered {
        put_str(&mut out, &rendered.text);
        put_u32(&mut out, rendered.spans.len() as u32);
        for span in &rendered.spans {
            put_span(&mut out, span);
        }
        // **The regions a reader sees greyed out**, which the rendering's text cannot answer for: they are spans of
        // the file the rendering *dropped*, so nothing in `text` names them.
        put_u32(&mut out, rendered.inactive.len() as u32);
        for span in &rendered.inactive {
            put_range(&mut out, *span);
        }
        // **The subset safe to paint**, separately from the branches an assumption decided.
        put_u32(&mut out, rendered.inactive_exact.len() as u32);
        for span in &rendered.inactive_exact {
            put_range(&mut out, *span);
        }
        // And **how many of them were a guess** — the number that decides whether a client may paint them.
        put_u32(&mut out, rendered.assumed_undefined as u32);
    }
    out
}

fn put_cooked_body(out: &mut Vec<u8>, reading: &CookedFile) {
    put_u32(out, reading.declarations.len() as u32);
    for fact in &reading.declarations {
        put_declaration(out, fact);
    }
    put_u32(out, reading.macros.len() as u32);
    for fact in &reading.macros {
        put_macro(out, fact);
    }
    put_u32(out, reading.diagnostics.len() as u32);
    for diagnostic in &reading.diagnostics {
        put_range(out, diagnostic.range);
        put_str(out, &diagnostic.message);
    }
    put_u32(out, reading.unplaced as u32);
    // **And its parameter table**, for exactly the same reason: a `DeclFact::parameters` handle is local to the
    // reading that issued it, so the table has to travel with the declarations or a warm start would resolve the
    // handles through an unrelated arena. Written after the type table because the decoder reads it there; both are
    // imported at [`ProjectIndex::insert_cooked`].
    put_params_store(out, &reading.parameters);
}

/// **One token of a rendering, with where it came from.** The origin is the half a `view` needs for navigation:
/// a token a macro produced has a call site and a definition, and a hit that dropped them would answer "go to
/// definition" with nothing for every token the file did not write itself.
fn put_span(out: &mut Vec<u8>, span: &preprocess::cooked::RenderedSpan) {
    put_range(out, span.cooked);
    match span.written {
        Some(range) => {
            put_u8(out, 1);
            put_range(out, range);
        }
        None => put_u8(out, 0),
    }
    put_range(out, span.reported);
    put_origin(out, &span.origin);
}

fn put_origin(out: &mut Vec<u8>, origin: &preprocess::expand::Origin) {
    use crate::preprocess::expand::Origin;
    match origin {
        Origin::Source => put_u8(out, 0),
        Origin::Expanded { invocations } => {
            put_u8(out, 1);
            put_u32(out, invocations.len() as u32);
            for invocation in invocations {
                put_str(out, &invocation.name);
                put_range(out, invocation.definition);
                put_range(out, invocation.name_at);
                put_range(out, invocation.call_site);
                match invocation.written_in {
                    None => put_u8(out, 0),
                    Some(macros::MacroFile::Here) => put_u8(out, 1),
                    Some(macros::MacroFile::Frame(frame)) => {
                        put_u8(out, 2);
                        put_u32(out, frame);
                    }
                }
            }
        }
        Origin::Pasted { call_site } => {
            put_u8(out, 2);
            put_range(out, *call_site);
        }
        Origin::Stringized { call_site } => {
            put_u8(out, 3);
            put_range(out, *call_site);
        }
    }
}

pub fn decode_the_cooked_reading(bytes: &[u8]) -> Result<CookedFile, DecodeError> {
    decode_the_cooked_record(bytes).map(|(reading, _)| reading)
}

pub fn decode_the_cooked_record(
    bytes: &[u8],
) -> Result<(CookedFile, Option<preprocess::cooked::RenderedCooked>), DecodeError> {
    let mut reader = Reader::new(bytes);
    if reader.take(COOKED_MAGIC.len())? != COOKED_MAGIC {
        return Err(DecodeError::NotASummary);
    }
    if reader.u32()? != COOKED_VERSION {
        return Err(DecodeError::UnsupportedVersion);
    }
    let kind = reader.u8()?;
    let mut declarations = Vec::new();
    for _ in 0..reader.count()? {
        declarations.push(get_declaration(&mut reader)?);
    }
    let mut macros = Vec::new();
    for _ in 0..reader.count()? {
        macros.push(get_macro(&mut reader)?);
    }
    let mut diagnostics = Vec::new();
    for _ in 0..reader.count()? {
        diagnostics.push(CookedDiagnostic {
            range: reader.range()?,
            message: reader.string()?,
        });
    }
    let unplaced = reader.u32()? as usize;
    // The reading's parameter table, written by [`put_cooked_body`] before the optional rendering.
    let parameters = get_params_store(&mut reader)?;
    let reading = CookedFile {
        declarations,
        parameters,
        macros,
        diagnostics,
        unplaced,
    };
    if kind != COOKED_HAS_A_RENDERING {
        return Ok((reading, None));
    }
    let text = reader.string()?;
    let mut spans = Vec::new();
    for _ in 0..reader.count()? {
        spans.push(get_span(&mut reader)?);
    }
    let mut inactive = Vec::new();
    for _ in 0..reader.count()? {
        inactive.push(reader.range()?);
    }
    let mut inactive_exact = Vec::new();
    for _ in 0..reader.count()? {
        inactive_exact.push(reader.range()?);
    }
    let assumed_undefined = reader.u32()? as usize;
    Ok((
        reading,
        Some(preprocess::cooked::RenderedCooked::from_parts(
            text,
            spans,
            inactive,
            inactive_exact,
            assumed_undefined,
        )),
    ))
}

fn get_span(reader: &mut Reader<'_>) -> Result<preprocess::cooked::RenderedSpan, DecodeError> {
    let cooked = reader.range()?;
    let written = match reader.u8()? {
        0 => None,
        _ => Some(reader.range()?),
    };
    let reported = reader.range()?;
    let origin = get_origin(reader)?;
    Ok(preprocess::cooked::RenderedSpan {
        cooked,
        written,
        reported,
        origin,
    })
}

fn get_origin(reader: &mut Reader<'_>) -> Result<preprocess::expand::Origin, DecodeError> {
    use crate::preprocess::expand::Origin;
    Ok(match reader.u8()? {
        0 => Origin::Source,
        1 => {
            let mut invocations = Vec::new();
            for _ in 0..reader.count()? {
                let name = reader.string()?;
                let definition = reader.range()?;
                let name_at = reader.range()?;
                let call_site = reader.range()?;
                let written_in = match reader.u8()? {
                    0 => None,
                    1 => Some(macros::MacroFile::Here),
                    _ => Some(macros::MacroFile::Frame(reader.u32()?)),
                };
                invocations.push(preprocess::expand::MacroInvocation {
                    name: name.into_boxed_str(),
                    definition,
                    name_at,
                    call_site,
                    written_in,
                });
            }
            Origin::Expanded { invocations }
        }
        2 => Origin::Pasted {
            call_site: reader.range()?,
        },
        3 => Origin::Stringized {
            call_site: reader.range()?,
        },
        _ => return Err(DecodeError::BadDiscriminant),
    })
}

/// **A cooked reading survives the round trip** — the record a warm start serves instead of rebuilding.
///
/// Every field of [`CookedFile`] is used at least once here: a fact with empty lists and one with each list filled,
/// a macro with a body range and one without, a diagnostic, and the unplaced count. A codec is tested by
/// round-tripping values rather than by pinning bytes — the bytes are an implementation detail, and what a caller
/// needs to know is that the values come back.
#[test]
fn a_cooked_reading_round_trips() {
    let reading = CookedFile {
        // **The reading's own parameter table**: a fact's `ParamsId` is local to the reading, so the table travels
        // with the record and `ProjectIndex::insert_cooked` imports it. Types need no table — each fact carries its
        // value.
        parameters: index::params::ParamsStore::from_entries(vec![
            vec![index::params::ParameterFact {
                name: Some("value".into()),
                declaration: CppSyntaxId::from_raw_parts(0, 0, 1).expect("a syntax id"),
                default_value: None,
                pack: false,
                type_of: DeclaredType::Computed(Arc::new(ComputedType::Primary(PrimaryType::Int))),
            }]
            .into_boxed_slice(),
        ]),
        declarations: vec![
            DeclFact {
                enumerator: false,
                name: "Widget".into(),
                scope: Some("std".into()),
                kind: DeclKind::Type,
                type_of: DeclaredType::None,
                returns: DeclaredType::None,
                parameters: index::params::ParamsId::NONE,
                // The class is not variadic; the function below is, which is how both values of the byte are
                // covered by the record that carries them.
                variadic_parameters: false,
                range: SourceRange::new(10, 20),
                name_range: SourceRange::new(16, 6),
                local: false,
                clean: true,
                split_by_a_directive: false,
                guard: FactGuard::Unconditional,
                access: Some(Access::Public),
                exported: true,
                // A round trip that always wrote one value would not notice a decoder that dropped the byte.
                definition: true,
                modifiers: DeclModifiers::default(),
                frees: 0,
                detail: summary::DeclDetail::in_a_box(summary::DeclDetail {
                    returns_in_the_class: None,
                    bases: vec!["Base".into()],
                    parameters: vec!["T".into()],
                    constraints: Vec::new(),
                    constraint_facts: Vec::new(),
                    requires_clause: Some("sizeof(T) > 0".into()),
                    parameter_defaults: Vec::new(),
                    parameter_list: None,
                    pattern: Some("Widget<T>".into()),
                    in_namespace: Some("std".into()),
                    reflection: Some(summary::ReflectionFact {
                        macro_name: "UPROPERTY".into(),
                        specifiers: vec!["EditAnywhere".into()],
                    }),
                    using_target: None,
                }),
            },
            DeclFact {
                enumerator: false,
                name: "f".into(),
                scope: None,
                kind: DeclKind::Function,
                type_of: DeclaredType::Computed(Arc::new(ComputedType::Primary(PrimaryType::Int))),
                returns: DeclaredType::Computed(Arc::new(ComputedType::Primary(PrimaryType::Void))),
                parameters: index::params::ParamsId::from_raw(0),
                // **The parameter list's own `...`, at `true`** — a function whose list has a parameter and the
                // marker beside it, which is the shape the byte exists for.
                variadic_parameters: true,
                range: SourceRange::new(40, 30),
                name_range: SourceRange::new(44, 1),
                local: true,
                clean: false,
                split_by_a_directive: true,
                guard: FactGuard::Unconditional,
                access: None,
                exported: false,
                // A round trip that always wrote one value would not notice a decoder that dropped the byte.
                definition: false,
                modifiers: DeclModifiers::default(),
                frees: 3,
                detail: summary::DeclDetail::in_a_box(summary::DeclDetail {
                    returns_in_the_class: None,
                    bases: Vec::new(),
                    parameters: Vec::new(),
                    constraints: vec!["SomeConcept<42>".into()],
                    // **A value argument travels through the cooked record too**, because a program read's facts
                    // are the same declaration records a summary holds — a decoder that dropped the tag here would
                    // answer `42` as a type on a warm start only.
                    constraint_facts: vec![Some(summary::ConstraintFact {
                        concept: "SomeConcept".into(),
                        arguments: vec![ConstraintArgument::Value("42".into())].into_boxed_slice(),
                    })],
                    requires_clause: None,
                    parameter_defaults: vec!["0".into()],
                    parameter_list: Some("(int a)".into()),
                    pattern: None,
                    in_namespace: None,
                    reflection: None,
                    using_target: None,
                }),
            },
        ],
        macros: vec![MacroFact {
            name: "_STD_BEGIN".into(),
            kind: MacroKind::Definition,
            function_like: false,
            body: MacroBody::Expression,
            value: Some(Box::from("namespace std {")),
            alias: None,
            range: SourceRange::new(1, 30),
            body_range: Some(SourceRange::new(20, 14)),
            guard: FactGuard::Unconditional,
            settles_the_name: true,
        }],
        diagnostics: vec![CookedDiagnostic {
            range: SourceRange::new(50, 3),
            message: "expected `;`".to_string(),
        }],
        unplaced: 2,
    };

    let bytes = encode_the_cooked_reading(&reading);
    let back = decode_the_cooked_reading(&bytes).expect("the bytes this encoder wrote decode");

    assert_eq!(back.declarations.len(), 2);
    assert_eq!(back.declarations[0].name, "Widget");
    assert_eq!(back.declarations[0].scope.as_deref(), Some("std"));
    assert_eq!(back.declarations[0].bases(), ["Base"]);
    assert_eq!(
        back.declarations[0].requires_clause(),
        Some("sizeof(T) > 0")
    );
    assert_eq!(back.declarations[0].pattern(), Some("Widget<T>"));
    // **A constraint's value argument comes back as a value**, not as a type named `42`: the record carries the
    // argument tag, and the cooked path is the one a warm start reads.
    assert_eq!(
        back.declarations[1].constraint_facts()[0]
            .as_ref()
            .map(|constraint| constraint.arguments.as_ref()),
        Some([ConstraintArgument::Value("42".into())].as_slice()),
        "the value argument survives the cooked record"
    );
    assert_eq!(back.declarations[0].range, SourceRange::new(10, 20));
    assert_eq!(back.declarations[0].access, Some(Access::Public));
    assert_eq!(
        back.declarations[0]
            .reflection()
            .map(|r| r.macro_name.as_str()),
        Some("UPROPERTY")
    );
    assert_eq!(back.declarations[1].frees, 3);
    assert!(back.declarations[1].local);
    assert!(back.declarations[1].split_by_a_directive);
    // **The list-level `...` survives the record**, at both values — the class above says `false`, the function
    // here says `true`, and a decoder that dropped the byte would answer `false` for both.
    assert!(!back.declarations[0].variadic_parameters);
    assert!(back.declarations[1].variadic_parameters);
    assert_eq!(back.macros.len(), 1);
    assert_eq!(back.macros[0].name, "_STD_BEGIN");
    assert_eq!(back.macros[0].body_range, Some(SourceRange::new(20, 14)));
    assert!(back.macros[0].settles_the_name);
    assert_eq!(back.diagnostics.len(), 1);
    assert_eq!(back.diagnostics[0].message, "expected `;`");
    assert_eq!(back.unplaced, 2);
    // **The parameter table travels with the facts that name it**, and the types travel as values on the facts.
    assert_eq!(
        back.parameters, reading.parameters,
        "the parameter table travels with the facts that name it"
    );
    assert_eq!(
        back.parameters
            .parameters(back.declarations[1].parameters)
            .first()
            .and_then(|parameter| parameter.name.as_deref()),
        Some("value"),
        "and the decoded fact's handle still names its entry"
    );
    assert_eq!(
        back.declarations[1].type_of,
        DeclaredType::Computed(Arc::new(ComputedType::Primary(PrimaryType::Int))),
        "the decoded fact carries its type value"
    );
    assert_eq!(
        back.declarations[1].returns,
        DeclaredType::Computed(Arc::new(ComputedType::Primary(PrimaryType::Void))),
        "and its return value"
    );

    // **The format's own guards**, which is what the magic and the version are for: a record from another
    // producer, or from a different layout, must be refused rather than decoded into facts nobody wrote.
    let mut other_record = encode_the_cooked_reading(&reading);
    other_record[0] = b'X';
    assert!(
        decode_the_cooked_reading(&other_record).is_err(),
        "a record whose magic is not a cooked reading's is refused"
    );
    let mut next_layout = encode_the_cooked_reading(&reading);
    next_layout[8..12].copy_from_slice(&0u32.to_le_bytes());
    assert!(
        decode_the_cooked_reading(&next_layout).is_err(),
        "and one written by a different layout is refused on its version"
    );
}

/// **A cooked record with its rendering round-trips** — the record the per-file cook writes and a hit is served from.
///
/// The spans are the half that makes a *hit* answerable: `Session::view` answers from a rendering, and an origin is
/// where "go to macro definition" gets its target. So the test builds one span of each origin kind, with the frame
/// of a definition from another file of a unit, and asserts they come back equal.
#[test]
fn a_cooked_record_with_its_rendering_round_trips() {
    use crate::preprocess::cooked::{RenderedCooked, RenderedSpan};
    use crate::preprocess::expand::{MacroInvocation, Origin};

    let reading = CookedFile::declarations(Vec::new());
    let span = |cooked: SourceRange, origin: Origin| RenderedSpan {
        cooked,
        written: Some(cooked),
        reported: cooked,
        origin,
    };
    let rendered = RenderedCooked::from_parts(
        "int x;".to_string(),
        vec![
            span(SourceRange::new(0, 3), Origin::Source),
            span(
                SourceRange::new(4, 1),
                Origin::Expanded {
                    invocations: vec![MacroInvocation {
                        name: "X".into(),
                        definition: SourceRange::new(10, 5),
                        name_at: SourceRange::new(17, 1),
                        call_site: SourceRange::new(30, 1),
                        written_in: Some(macros::MacroFile::Frame(3)),
                    }],
                },
            ),
            span(
                SourceRange::new(5, 1),
                Origin::Pasted {
                    call_site: SourceRange::new(40, 2),
                },
            ),
            span(
                SourceRange::new(5, 1),
                Origin::Stringized {
                    call_site: SourceRange::new(41, 2),
                },
            ),
        ],
        // **And the regions this configuration did not compile**, which no rendering text can answer for.
        vec![SourceRange::new(7, 9), SourceRange::new(20, 4)],
        // The subset whose decisions were exact, so one guess does not hide the others.
        vec![SourceRange::new(7, 9)],
        // With the count of branches that were a guess, so a warm start paints the same answer a cold one does.
        3,
    );

    let bytes = encode_the_cooked_record(&reading, Some(&rendered));
    let (back, rendering) =
        decode_the_cooked_record(&bytes).expect("the bytes this encoder wrote decode");
    assert_eq!(back.declarations.len(), reading.declarations.len());
    let rendering = rendering.expect("the record says it carries a rendering");
    assert_eq!(rendering.text, rendered.text);
    assert_eq!(
        rendering.spans, rendered.spans,
        "the spans, and where each token came from, are the record's reason to exist"
    );
    assert_eq!(
        rendering.inactive, rendered.inactive,
        "the inactive regions are the half a rendering cannot derive, so a warm start must get them back"
    );
    assert_eq!(
        rendering.inactive_exact, rendered.inactive_exact,
        "and the subset that is safe to paint is a separate answer"
    );
    assert_eq!(
        rendering.assumed_undefined, rendered.assumed_undefined,
        "and so is the count that says whether the spans were a guess"
    );

    // **And the record without one says so**, which is what a program read writes: facts, no per-file spans.
    let without = decode_the_cooked_record(&encode_the_cooked_reading(&reading)).expect("decodes");
    assert!(without.1.is_none());
}
