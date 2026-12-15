# The reading model: written tokens, cooked file trees, directives

This server reads one file in three layers. The layers are different facts about the same file, and a
question belongs to exactly one of them.

```text
WrittenTokenStream      what the reader typed, byte for byte
        |
        +-- DirectiveLayer        the file's `#` lines, read as directives
        |
        v
CookedFileTree          the file's own C++ with directives resolved, includes left as a boundary,
                        macros expanded and only the active branches present
        |
        v
index and semantic analysis
```

## WrittenTokenStream

The visible appearance layer. Its text is the exact buffer text, its tokens cover that text byte for
byte, and every offset is a file offset. It contains comments, directives, disabled branches,
whitespace and line breaks. It has no syntax tree and no scopes.

This is the layer every editor position starts from and every rendered range returns to. It is not a
fallback for a missing rendering: it is the correct reading for questions about the text itself.

In code: `Session::tokens_of` (`TokensOf`) — source, line index and `cpp_parser`'s own lexer tokens.
The lexer is the parser's lexer, so the token boundaries are the same boundaries the parser sees in
the cooked text.

## DirectiveLayer

Preprocessor directives are **lines, not C++ constructs**. They are read from the written token
stream, never from the cooked tree, because cooking removes them.

The directive layer answers:

- where a logical directive line starts and ends;
- which directive it is (`include`, `include_next`, `define`, `undef`, `if`, `ifdef`, `ifndef`,
  `elif`, `elifdef`, `elifndef`, `else`, `endif`, `pragma`, `error`, `warning`, `line`, null, unknown);
- its arguments, include form and header name, macro definition, and condition expression;
- its nesting depth in the conditional regions.

It does **not** evaluate conditions. Condition evaluation needs the macro table at that point and
belongs to the cook. The directive layer carries the condition as tokens; the cook is what decides
whether a branch is live.

In code: `cpp_toolchain::preprocess::directive::{scan_directives, Directive, SpannedDirective,
DirectiveKind, IncludeForm}` and `preprocess::FilePreprocessing`. The scanner already works on
`CppTokenData` and `source`; it does not need a syntax tree.

Directive hover and completion should be answered from this layer directly. They must not be
implemented by asking a C++ parser to parse a line as C++ or by searching the raw text for a
substring. A small directive parser or a token-only walk is enough; a full C++ grammar is not.

## CookedFileTree

The semantic layer. Cooking is **per file**:

- the file's own text is read;
- its directives are applied against the macro environment in force at that file;
- the active branch is kept and the inactive branches, comments and directive lines are removed;
- macro invocations are replaced by their expansions;
- `#include` is a **boundary**: the included file's tokens are not put in this tree. Each included
  file is also a file with its own cooked tree, reached through the include graph and the index.

The tree is what the C++ parser reads. The parser has no preprocessor grammar, no directive AST and
no `#` production. Its input must already be cooked; a `Hash` token reaching the grammar is a bug and
is asserted at the parser entry.

Cooking is not one syntax tree for a whole translation unit. Translation-unit-level facts (include
order, the macros an include brings in, conditional decisions across files) belong to the
preprocessing/unit layer; a file's semantic questions belong to its own tree.

Cooking is implemented by `cpp_toolchain::preprocess::cooked::{cook_with_file_and_features, render}`
and surfaces as `Session::view` / `FileView`. The rendered token stream records:

- `RenderedSpan::written`: where a rendered token came from in this file, when it was written
  literally here;
- `RenderedCooked::the_rendering_offset_of`: written offset to rendering offset;
- `RenderedCooked::written_at` / `written_span`: rendering offset or range to the written range;
- `RenderedSpan::reported` and macro provenance: where an expanded token should be reported, which
  is the macro invocation, not the body.

`FileView::reading_offset_of` / `file_offset_of` expose these over the view. A range returned by a
semantic query is a reading range until it passes through `file_offset_of` (or
`file_offset_of_end`). A client position is a file offset first and maps into the reading only when
the question needs meaning.

## Routing a question

| Question | Layer |
| --- | --- |
| cursor position, comments, folding, selection of text, directive completion, directive hover | WrittenTokenStream / DirectiveLayer |
| definition, declaration, type, member, overload, call, concept, semantic token colour | CookedFileTree, through the reading mapping |
| whether a branch is active, what a macro expands to, include resolution | preprocessing / units, over WrittenTokenStream |
| text of a generated token | macro provenance back to the invocation |

Hover is the reference flow:

```text
position
  -> WrittenTokenStream token
  -> is it inside a directive?
       yes: DirectiveLayer hover (header, macro, directive keyword)
       no:  map the file offset into the reading
            query the cooked tree
            map the result back to file offsets
```

A cursor in whitespace maps to the nearest written token; a cursor in a macro invocation maps to the
invocation's provenance, not to an arbitrary expansion token. A cursor in inactive code is still a
written token, but there is no cooked node for it: the answer is a preprocessor fact (inactive
region), not a fabricated C++ node.

## Current state

Already in place:

- the C++ grammar and AST no longer contain preprocessor directives;
- the parser rejects a `Hash` token at its entry (debug assertion);
- `Session::tokens_of` is the written token stream API;
- `Session::view` builds a per-file cooked view through the macro environment and include facts;
- the rendered token stream carries written/reading mappings and macro provenance;
- the directive scanner in `cpp_toolchain::preprocess::directive` reads directives from tokens;
- most semantic handlers now ask `Session::view`;
- folding, document links, code actions, signature macro queries and the written-position helpers
  use `Session::tokens_of`;
- signature resolution builds a rendering on demand instead of parsing written text.

Still transitional:

- `FileView::parse_with_family` masks `#` lines to spaces and parses the file's own text. It is the
  legacy written C++ tree: it is not cooked (macros are not expanded, both conditional branches
  remain, includes are absent) and it is not the written appearance layer either (it has a C++
  grammar and drops directive lines).
- `Session::view_of_the_file` returns that legacy tree. Hover, semantic tokens, document symbols,
  selection, documentation, format-string features, inlay hints, completion's fallback and
  untaken-branch classification still ask for it.
- the parser entry still sanitizes directive tokens (`without_preprocessor_directives`); the
  assertion only checks the post-sanitized stream.
- directive hover and completion are still assembled from separate text/helper paths rather than a
  single DirectiveLayer query.
- the environment-free file summary parses a masked raw view so that it can keep both branches. It
  is an index summary, not a semantic tree, but it still uses the masked parse.

## Order of work

1. Make the three entry points explicit and exclusive:
   - written tokens: `Session::tokens_of`;
   - directives: an analysis query over the written tokens and `scan_directives`;
   - cooked semantics: `Session::view` and its file/reading mapping.
2. Move directive hover and completion onto the DirectiveLayer. No C++ tree or raw parser for a
   directive line.
3. Move hover and the remaining semantic handlers off `view_of_the_file`:
   - locate the written token;
   - if it is a directive token, dispatch to DirectiveLayer;
   - otherwise map to the cooked tree and answer there;
   - map any result range back to file coordinates.
4. Move the text-shaped features (semantic tokens, documentation, selection, outline, inlay hints)
   onto the written token stream plus the DirectiveLayer, and the cooked tree plus the mapping where
   they need declarations. An outline that wants a declaration in an inactive branch must get it
   from preprocessor facts/tokens; reintroducing a raw C++ tree for it would restore the layer this
   design deletes.
5. Make `FileView::parse_with_family` cook (or delete it once `view_of_the_file` is gone).
6. Delete the parser's `without_preprocessor_directives` sanitizer; keep the entry assertion.
7. Decide the environment-free summary separately: either retain it as an explicitly documented
   all-branches index pass, or build it from tokens/directives rather than a masked C++ tree.

The end state has one visible reading (the written tokens), one semantic reading per file (the
cooked tree), and a directive layer that knows about directives without teaching the C++ grammar
about them.
