//! **Parameters as facts, built from the CST once.**
//!
//! A declaration's parameters are not text. The tree already has a `CppParam` for each one, the parameter's name, its
//! declarator, its default-value initializer and whether it is a pack. This module turns those nodes into storage
//! facts; no query may parse a parameter list again.
//!
//! **The list-level `...` is not one of these facts.** `void f(int, ...)` writes one `CppParam` and a `...` beside it,
//! and `void f(...)` writes no parameter at all — the marker is a token of the `CppParamList`, so no
//! [`ParameterFact`] describes it. It is read from the same list node by the builder that reads these facts
//! ([`parameter_facts_of`]'s callers) and stored on the declaration as
//! [`crate::DeclFact::variadic_parameters`], because a fact does not always have a `ParamsStore` that travels with it.
//! [`ParameterFact::pack`] is the other spelling and stays right here: `T... rest` writes its marker **inside** the
//! parameter node, and that one *is* a property of a parameter.
//!
//! **The type is a [`DeclaredType`], the same representation a [`DeclFact`](crate::summary::DeclFact)'s own types
//! use.** A parameter's type is the immutable [`ComputedType`](crate::index::types::ComputedType) the builder lowered
//! from the parameter's own `CppParam` node at construction — no handle, no arena, and no spelling field.
//! [`crate::ProjectIndex::parameter_type`] answers that value, and nothing re-parses a type on the way.
use cpp_parser::CppAstNode;
use cpp_parser::CppInitializer;
use cpp_parser::CppParam;
use cpp_parser::CppParamList;
use cpp_parser::CppSyntaxId;
use cpp_parser::CppTokenKind;
use smol_str::SmolStr;

use crate::cache::summary::DeclaredType;
use rustc_hash::FxHashMap;
use std::mem::size_of;
use std::sync::Arc;

/// **One parameter, as the CST declares it.** The declaration/default are `SyntaxId`s, not text; a default value can
/// be any expression (`std::map<int, int>{…}`, a lambda call, `sizeof(T) * 2`).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ParameterFact {
    pub name: Option<SmolStr>,
    /// The `Parameter` node itself. Resolving it gives the source spelling and the declaration's own ranges.
    pub declaration: CppSyntaxId,
    /// The initializer expression after `=`, when one is written.
    pub default_value: Option<CppSyntaxId>,
    /// **A parameter pack** — `T... rest`, `Args&&... args`, `double... rest`. Its marker is written inside the
    /// `Parameter` node, which is why it is a property of *this* fact; the C-style list-level `...` of
    /// `void f(int, ...)` is not a parameter and is stored on [`crate::DeclFact::variadic_parameters`] instead.
    pub pack: bool,
    /// **The type this parameter is declared with** — see [`DeclaredType`]. A summary's fact holds a handle into the
    /// one global store; a view fact holds the computed value, because a view has no store to intern into.
    pub type_of: DeclaredType,
}

/// **Read every parameter from a real `CppParamList`.** This is the only reader a fact builder calls.
pub fn parameter_facts_of(list: &CppParamList) -> Vec<ParameterFact> {
    list.get_params().map(fact_of).collect()
}

/// A handle to one parameter list in a [`ParamsStore`]; `u32::MAX` is `NONE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ParamsId(u32);

impl ParamsId {
    pub const NONE: ParamsId = ParamsId(u32::MAX);

    pub fn index(self) -> usize {
        self.0 as usize
    }

    pub fn raw(self) -> u32 {
        self.0
    }

    pub fn from_raw(raw: u32) -> ParamsId {
        ParamsId(raw)
    }

    pub fn is_none(self) -> bool {
        self == ParamsId::NONE
    }
}

/// **Parameter lists, hash-consed.** A declaration points at one entry; two declarations with the same parameter list
/// share it. Nothing here parses: the entries are built from CST facts and are immutable after indexing.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ParamsStore {
    /// **Shared `Arc` slices.** A caller that has to keep a parameter list past the summary's borrow (the cursor of
    /// `ProjectIndex::parameter_facts_of`) clones one refcount instead of copying the list — or needing a pointer into
    /// a map that may grow.
    entries: Vec<Arc<[ParameterFact]>>,
    ids: FxHashMap<Arc<[ParameterFact]>, ParamsId>,
}

impl ParamsStore {
    pub fn new() -> ParamsStore {
        ParamsStore::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn intern(&mut self, facts: Vec<ParameterFact>) -> ParamsId {
        if facts.is_empty() {
            return ParamsId::NONE;
        }
        let facts: Arc<[ParameterFact]> = Arc::from(facts);
        if let Some(id) = self.ids.get(&facts) {
            return *id;
        }
        let id = ParamsId(self.entries.len() as u32);
        self.entries.push(Arc::clone(&facts));
        self.ids.insert(facts, id);
        id
    }

    pub fn parameters(&self, id: ParamsId) -> &[ParameterFact] {
        self.get(id).unwrap_or(&[])
    }

    /// **The entry an id names, or `None`** — what a resolver that must tell "this store has no such list" from
    /// "this list is empty" asks. A store only ever interns a non-empty list (`NONE` is the empty answer), so the
    /// two are genuinely different questions: an id outside the table belongs to another arena.
    pub fn get(&self, id: ParamsId) -> Option<&[ParameterFact]> {
        self.entries.get(id.index()).map(|facts| facts.as_ref())
    }

    /// **The same list as a refcounted slice**, so a caller can hold it after the store/guard is gone. A miss is
    /// `None`; an empty list is represented by [`ParamsId::NONE`] and is answered by
    /// [`ParamsStore::shared_parameters`] with the shared empty slice.
    pub fn shared(&self, id: ParamsId) -> Option<Arc<[ParameterFact]>> {
        self.entries.get(id.index()).cloned()
    }

    /// **The list, or the shared empty slice** — the Arc-returning counterpart of [`ParamsStore::parameters`].
    pub fn shared_parameters(&self, id: ParamsId) -> Arc<[ParameterFact]> {
        self.shared(id).unwrap_or_else(|| no_parameters().clone())
    }

    pub fn entries(&self) -> &[Arc<[ParameterFact]>] {
        &self.entries
    }

    /// Rebuild a local table from a decoded record. Entry order is the local ID.
    pub fn from_entries(entries: Vec<Box<[ParameterFact]>>) -> ParamsStore {
        let mut store = ParamsStore::new();
        for facts in entries {
            store.intern(facts.into_vec());
        }
        store
    }

    /// **Import another store's local handles**, deduplicating against this one.
    pub fn import(&mut self, from: &ParamsStore) -> FxHashMap<ParamsId, ParamsId> {
        let mut mapping = FxHashMap::default();
        for (at, facts) in from.entries.iter().enumerate() {
            mapping.insert(ParamsId(at as u32), self.intern(facts.to_vec()));
        }
        mapping
    }

    /// Lower-bound heap accounting, in the same style as the type store.
    pub fn accounting(&self) -> usize {
        self.entries.len() * size_of::<Arc<[ParameterFact]>>()
            + self
                .entries
                .iter()
                .map(|facts| facts.len() * size_of::<ParameterFact>())
                .sum::<usize>()
            + self.ids.len() * size_of::<(Arc<[ParameterFact]>, ParamsId)>()
    }
}

/// **The one empty parameter list** — the answer for a function with no parameters or an unknown fact. It is one
/// allocation for the process, not one per query.
pub fn no_parameters() -> &'static Arc<[ParameterFact]> {
    static EMPTY: std::sync::OnceLock<Arc<[ParameterFact]>> = std::sync::OnceLock::new();
    EMPTY.get_or_init(|| Arc::from(Vec::<ParameterFact>::new()))
}

fn fact_of(parameter: CppParam) -> ParameterFact {
    let default_value = parameter
        .get_default_value()
        .map(|initializer: CppInitializer| CppSyntaxId::from_node(initializer.syntax()));

    ParameterFact {
        name: parameter.get_name_text().map(SmolStr::from),
        declaration: CppSyntaxId::from_node(parameter.syntax()),
        default_value,
        pack: parameter
            .syntax()
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .any(|token| CppTokenKind::from(token.kind()) == CppTokenKind::Ellipsis),
        // **No type yet.** Lowering it is the fact builder's step — the summary's
        // (`crate::sema::declarations::fact_for`) and the view synthesizer's (`crate::index::project`), both of
        // which apply the declaration's template parameters and store a `ComputedType`. This reader is the CST half
        // only.
        type_of: DeclaredType::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpp_parser::{CppParser, ParserConfig};

    fn parameter_list(source: &str) -> CppParamList {
        let tree = CppParser::parse(source, ParserConfig::default());
        tree.get_red_root()
            .descendants()
            .find_map(CppParamList::cast)
            .expect("a parameter list")
    }

    fn parameters(source: &str) -> Vec<ParameterFact> {
        parameter_facts_of(&parameter_list(source))
    }

    /// **The list-level `...` is a token of the list, and a pack is a token of a parameter.**
    ///
    /// The two spellings are one token kind in the lexer and different facts here: `void f(int, ...)` writes one
    /// `CppParam` and the marker beside it, `void f(...)` writes no parameter at all, and `T... rest` /
    /// `Args&&... args` write the marker **inside** the `Parameter` node. The first two are
    /// [`crate::DeclFact::variadic_parameters`] (read from `CppParamList::is_variadic` by the fact builders); the last
    /// two are [`ParameterFact::pack`]. Mixing them would make `(...)` unrepresentable as a list with no parameters and
    /// would call every pack a variadic list.
    #[test]
    fn a_trailing_ellipsis_is_the_lists_own_token() {
        let list = parameter_list("void f(int a, ...);\n");
        assert!(list.is_variadic(), "the trailing `...` belongs to the list");
        let facts = parameter_facts_of(&list);
        assert_eq!(facts.len(), 1, "and it is not a parameter of its own");
        assert!(!facts[0].pack, "`int a` is not a pack");

        let list = parameter_list("void f(...);\n");
        assert!(list.is_variadic(), "`(...)` is variadic");
        assert_eq!(
            parameter_facts_of(&list).len(),
            0,
            "and writes no parameter — the empty list is `NONE`, which is why the list's bit is on the fact"
        );

        for source in ["void f(T... rest);\n", "void f(Args&&... args);\n"] {
            let list = parameter_list(source);
            assert!(
                !list.is_variadic(),
                "a pack is the parameter's marker, not the list's: {source:?}"
            );
            let facts = parameter_facts_of(&list);
            assert_eq!(facts.len(), 1, "one parameter in {source:?}");
            assert!(facts[0].pack, "and it is the pack: {source:?}");
        }

        let list = parameter_list("void f(int a, double b);\n");
        assert!(!list.is_variadic(), "an ordinary list has no `...`");
        assert!(
            parameter_facts_of(&list).iter().all(|fact| !fact.pack),
            "and no pack"
        );

        // **A `...` written inside a default's literal is not the list's token**, which is the false positive a scan
        // of the display spelling produced: `void log(const char* dots = "...")` is not variadic.
        let list = parameter_list("void f(const char* text = \"...\");\n");
        assert!(!list.is_variadic());
        assert!(
            parameter_facts_of(&list)[0].default_value.is_some(),
            "the default is an initializer node, not part of the list's tokens"
        );
    }

    #[test]
    fn names_defaults_and_packs_come_from_the_tree() {
        let facts =
            parameters("void f(int a, std::map<int, int> m = {{1, 2}}, auto... rest, ...);\n");
        assert_eq!(
            facts.len(),
            3,
            "the trailing ellipsis is a token, not a CppParam"
        );
        assert_eq!(facts[0].name.as_deref(), Some("a"));
        assert!(facts[0].default_value.is_none());
        assert_eq!(facts[1].name.as_deref(), Some("m"));
        assert!(
            facts[1].default_value.is_some(),
            "a braced default is an initializer node, not a string"
        );
        assert_eq!(facts[2].name.as_deref(), Some("rest"));
        assert!(facts[2].pack);
        // **The CST reader states no type** — lowering is the fact builder's step, and both builders fill it in.
        // See `sema::declarations::fact_for` and `fact_from_binding_with`; the structural lowering itself is pinned
        // by `tests/params.rs` and by `sema::overload`'s own tests.
        assert_eq!(facts[2].type_of, DeclaredType::None);
    }

    #[test]
    fn equal_parameter_lists_share_one_entry() {
        let facts = parameters("void f(int a, double b);\n");
        let mut store = ParamsStore::new();
        let first = store.intern(facts.clone());
        let second = store.intern(facts);
        assert_eq!(first, second);
        assert_eq!(store.len(), 1);
        assert_eq!(store.parameters(first).len(), 2);
        assert!(store.accounting() > 0);
        assert_eq!(store.intern(Vec::new()), ParamsId::NONE);
    }

    #[test]
    fn importing_a_local_table_rebases_its_handles() {
        let mut source = ParamsStore::new();
        let first = source.intern(parameters("void f(int a);\n"));
        let second = source.intern(parameters("void f(int a);\n"));
        // Two entries here are possible only if the facts differ; make one differ explicitly.
        let _ = second;
        let different = source.intern(parameters("void g(double b);\n"));

        let mut destination = ParamsStore::new();
        let mapping = destination.import(&source);
        assert_eq!(mapping.len(), source.len());
        assert_eq!(
            destination.parameters(mapping[&first]).len(),
            source.parameters(first).len()
        );
        assert!(mapping.contains_key(&different));
    }

    /// **A shared parameter list is owned by its `Arc`, not by a slot in the store.** Growing the store until its
    /// vectors reallocate must not invalidate a list a caller is still holding.
    #[test]
    fn a_shared_parameter_list_survives_store_growth() {
        let mut store = ParamsStore::new();
        let first = store.intern(parameters("void f(int a);\n"));
        let held = store.shared(first).expect("the first list is interned");
        for index in 0..2048 {
            store.intern(parameters(&format!("void g{index}(double x, int y);\n")));
        }
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].name.as_deref(), Some("a"));
        assert!(Arc::ptr_eq(
            &held,
            &store
                .shared(first)
                .expect("the same list is still in the store")
        ));
    }

    #[test]
    fn an_unnamed_parameter_keeps_its_node() {
        let facts = parameters("void f(int);\n");
        assert_eq!(facts.len(), 1);
        assert!(facts[0].name.is_none());
        assert!(!facts[0].declaration.get_range().is_empty());
    }
}
