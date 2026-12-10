//! **`access-invisible`**: a member reached from somewhere that may not reach it.
//!
//! ```cpp
//! class Widget {
//!     int secret;              // private: `class` starts private
//! public:
//!     int size;
//! };
//!
//! Widget w;
//! w.size;      // fine
//! w.secret;    // `secret` is private and this is not Widget's own code
//! ```
//!
//! # Only this file, and that is the whole scope of the check
//!
//! Both sides of the question have to be **in the file being checked**:
//!
//! ```text
//!   the member        declared by a class whose definition is here, so that its access specifiers can be read
//!   the access        written here, which is where the reader is looking
//! ```
//!
//! A member of a class from a header is **not** judged — not even when the header has been read and the access is
//! plainly private. A class's accessibility is a fact about a **class**, and a class is defined once and included
//! everywhere; a check that read one from another file would be answering about that file's text in this one, and
//! the answer would be wrong for every translation unit that sees a different definition. The same reason the
//! `#include`-level checks stay out of headers runs the other way here: **this analysis checks the file it is
//! given**.
//!
//! # How the two facts are found
//!
//! The member's declaration is a node in this file's tree, found by the range the member list reports — so the
//! class that holds it is found by walking **up** from it, whichever node kind the grammar gave the class. The
//! access specifier in force at a member is then found by reading the class body's text **in order**: the last
//! `public:`/`protected:`/`private:` written before the member, or the class's own default (`class` is private,
//! `struct` is public).
//!
//! Read as text rather than as nodes because a class body is where a checker is most likely to meet a construct the
//! grammar recovered around, and because the question — "which of the three labels is above this line" — is a
//! question about lines.

use super::is_a_class_definition;
use crate::Known;
use crate::ScopeKind;
use crate::file::coordinates::FileOffset;
use cpp_parser::CppClassDef;
use cpp_parser::CppSyntaxNode;
use cpp_parser::CppTokenKind;
use cpp_parser::source_range;
use cpp_parser::token_at;
use cpp_parser::typed_descendants;

use super::{Check, CheckContext, DiagnosticCode};

/// **`access-invisible`** — see the module documentation.
pub struct AccessInvisible;

/// Which of the three labels is in force.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Public,
    Protected,
    Private,
}

impl Access {
    /// The name a message spells — the keyword the reader wrote.
    fn keyword(self) -> &'static str {
        match self {
            Access::Public => "public",
            Access::Protected => "protected",
            Access::Private => "private",
        }
    }
}

impl Check for AccessInvisible {
    const CODES: &'static [DiagnosticCode] = &[DiagnosticCode::AccessInvisible];

    fn check(context: &mut CheckContext<'_>) {
        // **Only a name this file declares can be judged.** Both sides of this rule have to be in the file being
        // checked (see the module documentation), so a member whose name no fact of this file records cannot produce
        // a finding — and finding out that it is not there costs an inference per access. Measured on
        // `LuaSyntaxTree.cpp`: the rule is the most expensive one at ~230 ms, and almost every access it looked at
        // was `tokens.size()`, `e.U.Start.Kind` — members of classes from other files, which this rule never judges.
        let declared_here: std::collections::HashSet<&str> = context
            .summary
            .declarations
            .iter()
            .map(|fact| fact.name.as_str())
            .collect();

        // **Every member access in this file's own text**, by the sema layer's definition — see
        // `CheckContext::member_accesses` for why the node kind cannot be trusted for this question, and why this
        // check found nothing at all until it stopped filtering on `MemberExpr`.
        for (node, access) in context.member_accesses() {
            if access.member.is_empty() || !declared_here.contains(access.member.as_str()) {
                continue;
            }

            let Known::Yes((object, _)) = context.type_of(&access.object) else {
                continue;
            };
            // **The object's class has to be one this file declares** — which is this rule's own scope, not an
            // optimisation: a member of a class from a header is not judged (see the module documentation), and the
            // member list of such a class is where a pull spends its time. Measured on a 35-line file that includes
            // `<vector>`: one `items_.size()` asked for `std::vector`'s members — ten bases and the walk that walks
            // them — to find a `size` whose declaration is not in this file, and the rule cost **263 ms** of a
            // 271 ms diagnostic pass. The test is `direct_members`' own first question, so a class this file
            // declares at all still reaches the member query below.
            // **The spelling is relative to the namespace the access is written in.** The object`s type spells its
            // class as the reader wrote it — inside `namespace n`, a parameter of type `Holder` spells `Holder` —
            // while the scope tree keys a class by its qualified name (`n::Holder`). Using the spelling as a key
            // made the rule silent for every class in a namespace and correct at global scope: measured on
            // `C:\Users\zc\Desktop\cpp_template` (`corpus/findings/members2.cpp`).
            let offset = usize::from(node.text_range().start());
            let Some(class_spelling) =
                the_class_in_scope(context, offset, object.class_name().unwrap_or_default())
            else {
                continue;
            };
            if context
                .view
                .scopes
                .scope_with_qualified_name(&class_spelling)
                .is_none()
            {
                continue;
            }
            let Known::Yes(members) = context.model.members_of(&class_spelling) else {
                continue;
            };
            let Some(member) = members
                .members
                .iter()
                .find(|member| context.index().member_name(member) == access.member)
            else {
                // Not this rule's question: a name that is not there is `undefined-field`'s.
                continue;
            };
            let Some(member_range) = context
                .index()
                .member_fact(member)
                .map(|fact| fact.range.start_offset)
            else {
                continue;
            };

            // **The declaration of that member, in this file** — found by the range the member list reports, which
            // is the name's. The range is the **file's** (the fact belongs to the file's arena), and this check's
            // tree is the rendering, so it is mapped before it is used as a tree offset. A member declared in
            // another file is not here, and this check does not judge it, so the node must also be one this file
            // wrote (see `own_syntax_nodes`).
            //
            // **Not `own_syntax_nodes().find(..)`**, which is what this was: that iterator walks the whole file's
            // tree, and it did so **once per member access**. Measured on `LuaSyntaxTree.cpp` — a 2 800-line file
            // with several hundred accesses — the rule cost **234 ms**, and the walk is hidden behind the type gate:
            // `CPPLS_NO_INFERENCE=1` makes the rule answer before it ever gets here, so the A/B that attributed
            // 96% of the layer to inference did not see it. A token at the offset and its ancestors reach the same
            // node in O(depth).
            let Some(in_the_rendering) = context
                .view
                .reading_offset_of(FileOffset::new(member_range))
            else {
                continue;
            };
            let member_range = in_the_rendering.get();
            let Some(declaration) = declaration_starting_at(context, member_range) else {
                continue;
            };
            if !context
                .view
                .was_written_here(source_range(declaration.text_range()))
            {
                continue;
            }
            let Some(class) = enclosing_definition(&declaration) else {
                continue;
            };

            let visibility = visibility_of(&class, member_range);
            if visibility == Access::Public {
                continue;
            }

            // **The access is inside the class that declares it**: a member function of `Widget` may read
            // `Widget::secret`. Anything else — another class, a free function, a nested lambda outside — may not.
            if enclosing_definition(&node).is_some_and(|holder| same_node(&holder, &class)) {
                continue;
            }

            // **…and an out-of-class definition has no `ClassDef` above it in the tree at all.** `inline _bstr_t&
            // _bstr_t::operator=(const _bstr_t& s) { m_Data = s.m_Data; }` is `_bstr_t`'s own code, but the class is written
            // in the *specifier*, so `enclosing_definition` reads `None` and this rule could not fire. The scope tree has
            // the answer — the definition opens a function scope named for its class, and the walk up from the access reaches
            // a Class scope whose qualified name is the class. Measured on MSVC's `comutil.h`: seven findings, every one of
            // them the declaring class's own member function, six of them defined out of class.
            if let (Some(inside), Some(declared)) = (
                the_class_the_reader_is_in(context, &node),
                first_word_after_the_keyword(&class),
            ) && (inside == declared || inside.ends_with(&format!("::{declared}")))
            {
                continue;
            }

            // **And a `friend` may touch what is private.** `_bstr_t` declares `friend class _variant_t;`, whose members
            // then read `_bstr_t`'s privates — the shape the standard's own operators and every `_com_ptr_t`-style wrapper
            // is built from. The rule is written in the declaring class's own body, which is in this file (the member's
            // declaration was found here), so the friend declarations are read from the tree rather than from a fact.
            // Measured on MSVC's `comutil.h`: seven `AccessInvisible` findings, every one of them a friend's own code.
            if enclosing_definition(&node)
                .is_some_and(|accessing| declares_the_friend(&class, &accessing))
            {
                continue;
            }

            context.add(
                DiagnosticCode::AccessInvisible,
                access.member_range,
                access.member.clone(),
                t!(
                    "`%{member}` is %{visibility} in the class that declares it, and this is not that class's own code",
                    member = access.member,
                    visibility = visibility.keyword()
                ),
            );
        }
    }
}

/// The nearest ancestor that is a **class definition** — `class`, `struct`, `union`.
///
/// Asked of the tree, which has a node for it: `Declaration > DeclSpecifierSeq > ClassDef`, with a `ClassKeyword`
/// or `StructKeyword` token inside. This was a text test — *does the text start with `class ` and hold a `{`* — and
/// that is a decision made by reading punctuation, which is how the check layer produced its one false positive so
/// far (see `assignment_in_condition`).
/// **Does `declaring` name `accessing` as a friend?** — `friend class X;`, `friend struct X;`, `friend X;`.
///
/// The names are compared by **spelling**, taken from the friend declaration's own text and from the accessing
/// **The class an access is about, as a name the scope tree knows.**
///
/// The resolved spelling when the class is not nested in a namespace; otherwise the qualified name built from the
/// **enclosing namespaces of the access site**, innermost first. `None` when neither is a class this file declares,
/// which is where the caller stops.
fn the_class_in_scope(context: &CheckContext<'_>, at: usize, spelling: &str) -> Option<String> {
    let scopes = &context.view.scopes;
    if scopes.scope_with_qualified_name(spelling).is_some() {
        return Some(spelling.to_string());
    }
    if spelling.is_empty() || spelling.contains("::") {
        return None;
    }
    let scope = scopes.scope_at(at)?;
    for id in scopes.scopes_visible_from(scope) {
        let Some(data) = scopes.scope(id) else {
            continue;
        };
        if data.kind != ScopeKind::Namespace {
            continue;
        }
        let Some(space) = scopes.qualified_name_of(id) else {
            continue;
        };
        let candidate = format!("{space}::{spelling}");
        if scopes.scope_with_qualified_name(&candidate).is_some() {
            return Some(candidate);
        }
    }
    None
}

/// **The qualified name of the class the reader is inside at `node`**, from the scope tree.
///
/// The tree cannot answer it for an out-of-class definition — the class is written in the specifier and there is no
/// `ClassDef` ancestor — while the scope tree can: the definition opens a function scope named `_bstr_t::operator=`,
/// whose parent is the class scope. `None` when the node is in no class at all, which is the ordinary free function.
fn the_class_the_reader_is_in(context: &CheckContext<'_>, node: &CppSyntaxNode) -> Option<String> {
    let at = source_range(node.text_range()).start_offset;
    let mut scope = context.view.scopes.scope_at(at);
    while let Some(id) = scope {
        let data = context.view.scopes.scope(id)?;
        if matches!(data.kind, ScopeKind::Class) {
            return data.name.as_deref().map(str::to_string);
        }
        scope = data.parent;
    }
    None
}

/// **Does `declaring` name `accessing` as a friend?** — `friend class X;`, `friend struct X;`, `friend X;`.
///
/// The names are compared by **spelling**, taken from the friend declaration's own text and from the accessing
/// class's own keyword line. `friend class _variant_t;` inside `_bstr_t` then permits `_variant_t`'s members to
/// read `_bstr_t`'s privates, which is what the standard library's own wrappers are written to do.
fn declares_the_friend(declaring: &CppSyntaxNode, accessing: &CppSyntaxNode) -> bool {
    use cpp_parser::{CppAstNode, CppClassDef, CppFriendDecl};
    let Some(name) = CppClassDef::cast(accessing.clone()).and_then(|class| class.get_name_text())
    else {
        return false;
    };
    // **The friend's own name**, not the declaration's text: `friend class AB;` does not grant `A` anything, which a
    // `contains` test said it did.
    typed_descendants::<CppFriendDecl>(declaring)
        .any(|friend| friend.get_name_text().as_deref() == Some(name.as_str()))
}

/// **The class's own name** — the definition's name, not the first word of its text.
fn first_word_after_the_keyword(definition: &CppSyntaxNode) -> Option<String> {
    use cpp_parser::CppAstNode;
    CppClassDef::cast(definition.clone()).and_then(|class| class.get_name_text())
}

fn enclosing_definition(node: &CppSyntaxNode) -> Option<CppSyntaxNode> {
    let mut current = node.parent();
    while let Some(ancestor) = current {
        if is_a_class_definition(&ancestor) {
            return Some(ancestor);
        }
        current = ancestor.parent();
    }
    None
}

/// **The outermost node of the tree that starts at `offset`** — the declaration a member fact's range names.
///
/// The token at that offset and its ancestors are the only nodes that can start there, so this is O(depth) where
/// [`super::CheckContext::own_syntax_nodes`] is O(the file). Ancestors come innermost first, and the old walk
/// answered with the first node in *pre-order* — the outermost — so the last match is the one to keep.
fn declaration_starting_at(context: &CheckContext<'_>, offset: usize) -> Option<CppSyntaxNode> {
    let token = token_at(context.tree(), offset)?;
    token
        .parent_ancestors()
        .filter(|node| usize::from(node.text_range().start()) == offset)
        .last()
}

/// Whether two handles are the same node — by range, because a node is a handle and two handles to one node are not
/// equal in any useful sense.
fn same_node(left: &CppSyntaxNode, right: &CppSyntaxNode) -> bool {
    left.text_range() == right.text_range() && left.kind() == right.kind()
}

/// **Which label is in force at an offset inside a class definition.**
///
/// Two facts, both from the typed layer:
///
/// ```text
///   the default    the definition's own keyword token: `class` starts private, `struct`/`union` start public
///   the last label the last `CppAccessSpecifier` node written **before** the member, in the order the class body
///                  holds its children — read through `get_keyword`, so the three labels are one type
/// ```
///
/// This was a scan of the body's text for `:` and the word before it, which is a decision made by reading
/// punctuation — and the one the check layer's own rule forbids, for the reason the rule exists: a `:` inside a
/// string literal in a default argument is not a label, and text cannot tell.
fn visibility_of(class: &CppSyntaxNode, offset: usize) -> Access {
    use cpp_parser::{CppAccessSpecifier, CppAstNode, CppAstToken, CppClassBody};

    let mut in_force = default_access_of(class);

    let Some(body) = CppClassDef::cast(class.clone())
        .and_then(|definition| definition.children::<CppClassBody>().next())
    else {
        return in_force;
    };

    for child in body.syntax().children() {
        // Nothing after the member is in force *at* the member.
        if usize::from(child.text_range().start()) >= offset {
            break;
        }
        let Some(specifier) = CppAccessSpecifier::cast(child) else {
            // A member or anything else: the label in force is unchanged.
            continue;
        };
        in_force = match specifier
            .get_keyword()
            .map(|keyword| CppTokenKind::from(keyword.syntax().kind()))
        {
            Some(CppTokenKind::PublicKeyword) => Access::Public,
            Some(CppTokenKind::ProtectedKeyword) => Access::Protected,
            Some(CppTokenKind::PrivateKeyword) => Access::Private,
            _ => in_force,
        };
    }

    in_force
}

/// **The access a class definition starts with**, read from its own keyword.
///
/// `class` is private and `struct`/`union` are public — the language's rule, and the reason the keyword is a token
/// this asks for rather than a word compared against a header's spelling.
fn default_access_of(class: &CppSyntaxNode) -> Access {
    use cpp_parser::{CppAstNode, CppClassDef};

    // **The definition's own key**, which the typed node keeps: `struct` and `union` are public, `class` is private, and
    // anything this walk does not recognise is treated as public — the direction the old fallback took.
    CppClassDef::cast(class.clone()).map_or(Access::Public, |definition| {
        if definition.is_struct() || definition.is_union() {
            Access::Public
        } else {
            Access::Private
        }
    })
}
