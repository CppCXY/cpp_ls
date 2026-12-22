//! **`auto it = container.find(key);` on a `const` container** — the reported shape from an editor.
//!
//! ```cpp
//! std::string GetOption(const std::map<std::string, std::string, std::less<>> &configMap, const std::string &key) {
//!     auto it = configMap.find(key);
//!     if (it != configMap.end()) {
//!         return it->second;      // ← "the type of `it` is not known here"
//!     }
//!     return "";
//! }
//! ```
//!
//! Measured on `CodeFormatCore/src/Config/LuaStyle.cpp:20` of `EmmyLuaCodeStyle`: `it` was typed
//! `_Tree_const_iterator<_Scary_val>` — the standard library's member alias read through one level of substitution,
//! with a template parameter left standing — and `it->second` answered *"has no member `second`"*.
//!
//! # Why the iterator alias, and then its element
//!
//! [`cpp_code_analysis`]'s call layer answers an iterator-producing member (`begin`, `find`, `lower_bound`, …) with
//! the **container's iterator alias** (`std::map<…>::const_iterator`): that is what `auto it = …` really declares,
//! and showing the element there was a wrong type. The iterator class is still not instantiated; the two things a
//! reader writes next (`*it`, `it->second`) recover the element from the alias spelling, where the element is the
//! actual member-bearing type.
//!
//! The old path was answering nothing for this shape, and the reason was one `const&`: `range_element_of` matched
//! `Type::Named` alone, while a by-reference parameter's type is `Qualified`/`Reference` around it. That part of the
//! rule remains — the alias is built from the transparent container spelling.
//!
//! The fixture keeps the names the standard library uses because the element rule keys on the container's *name*
//! (`map`, `vector`, …) — the rule is the standard's, and a type this analysis cannot see into must be recognised by
//! the name the standard gave it.

use cpp_code_analysis::FileView;
use cpp_code_analysis::{
    CompilerConfig, Known, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
};
use cpp_parser::CppSyntaxNode;

const SOURCE: &str = "\
namespace std {
struct string {
    friend bool operator!=(const string &, const string &);
};

template <class A, class B>
struct pair {
    A first;
    B second;
};

template <class Traits>
struct _Tree_val {
    using value_type = typename Traits::value_type;
};

template <class Traits>
struct _Tree_const_iterator {
    using value_type = typename _Tree_val<Traits>::value_type;

    const value_type* operator->() const;
};

template <class Traits>
struct _Tree {
    using _Scary_val = _Tree_val<Traits>;
    using const_iterator = _Tree_const_iterator<_Scary_val>;

    const_iterator find(int key) const;
    const_iterator end() const;
};

template <class Key, class Value>
struct _Tmap_traits {
    using value_type = pair<const Key, Value>;
};

template <class Key, class Value, class Compare>
struct map : _Tree<_Tmap_traits<Key, Value>> {
    using _Mybase = _Tree<_Tmap_traits<Key, Value>>;
    using const_iterator = typename _Mybase::const_iterator;
};

template <class T>
struct vector {
    struct iterator {
        T &operator*() const;
    };
    iterator begin();
    iterator end();
};
}  // namespace std

std::string GetOption(const std::map<std::string, std::string, int> &configMap) {
    auto it = configMap.find(0);
    if (it != configMap.end()) {
        return it->second;
    }
    return 0;
}
";

/// **The innermost node written exactly like this** — a `CallExpr` rather than the `Initializer` that holds it, an
/// `MemberExpr` rather than the statement around it. `descendants()` is pre-order, so the *first* match is the
/// outermost node with that text, which is the wrong one to ask a type question about; an `Initializer` and its
/// expression have the same text and the same span, so the depth is what tells them apart.
fn the_node(view: &FileView, text: &str) -> CppSyntaxNode {
    view.root
        .descendants()
        .filter(|node| node.text() == text)
        .max_by_key(|node| node.ancestors().count())
        .unwrap_or_else(|| panic!("`{text}` is in the tree"))
}

const SOURCE_WITH_VECTOR: &str = "\
namespace std {
template <class T> struct vector {
    struct iterator { T &operator*() const; };
    iterator begin();
    iterator end();
};
}
void f() {
    std::vector<int> values;
    auto it = values.begin();
    int value = *it;
    (void)value;
}
";

/// **`auto it = values.begin()` is the iterator alias, and `*it` is the element** — the two answers the editor asked
/// for separately. The alias is what the declaration really is; the element is the only thing a dereference means,
/// and recovering it from the alias keeps both true.
#[test]
fn an_auto_from_begin_is_the_iterator_alias_and_its_deref_is_the_element() {
    let memory = MemoryFiles::new().with_file("/p/a.cpp", SOURCE_WITH_VECTOR);
    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default(),
    );
    session.add_project_files([std::path::PathBuf::from("/p/a.cpp")]);
    session.index_everything();
    let view = session
        .view_of_the_rendering_now("/p/a.cpp")
        .expect("the file is readable");

    let Known::Yes(iterator) =
        session.type_of_the_expression(&view, &the_node(&view, "values.begin()"))
    else {
        panic!("`values.begin()` answers the vector's iterator alias");
    };
    assert_eq!(
        iterator.type_of, "std::vector<int>::iterator",
        "`auto it = values.begin()` declares an iterator, not its element"
    );

    let Known::Yes(element) = session.type_of_the_expression(&view, &the_node(&view, "*it")) else {
        panic!("`*it` answers the element the iterator ranges over");
    };
    assert_eq!(
        element.type_of, "int",
        "the alias is still dereferenced to the element"
    );
}

const SOURCE_WITHOUT_PAIR: &str = "\
namespace std {
template <class K, class V> struct map {
    struct iterator { };
    iterator find(int key) const;
};
}
void f() {
    std::map<int, int> values;
    auto it = values.find(0);
    int value = it->second;
    (void)value;
}
";

/// **The pair members are a shape, even when the standard library's `pair` declaration was never read.** This is
/// the real-map case: `std::map::find` yields an iterator alias, the alias's element is `std::pair<const K, V>`, and
/// `second` must be typed from the arguments rather than from a `pair` fact the index does not hold.
#[test]
fn a_map_pair_member_is_typed_without_a_pair_declaration() {
    let memory = MemoryFiles::new().with_file("/p/a.cpp", SOURCE_WITHOUT_PAIR);
    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default(),
    );
    session.add_project_files([std::path::PathBuf::from("/p/a.cpp")]);
    session.index_everything();
    let view = session
        .view_of_the_rendering_now("/p/a.cpp")
        .expect("the file is readable");

    let Known::Yes(second) = session.type_of_the_expression(&view, &the_node(&view, "it->second"))
    else {
        panic!("`it->second` is typed from the pair's arguments");
    };
    assert_eq!(second.type_of, "int");

    let Known::Yes(list) = session.members_of(&view, "std::pair<int, int>") else {
        panic!("the pair lists its two fields without a declaration");
    };
    let names: Vec<String> = list
        .members
        .iter()
        .map(|member| session.index().member_name(member))
        .collect();
    assert_eq!(names, ["first", "second"]);
}

#[test]
fn a_find_on_a_const_container_is_the_iterator_alias_it_returns() {
    let memory = MemoryFiles::new().with_file("/p/a.cpp", SOURCE);
    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default(),
    );
    session.add_project_files([std::path::PathBuf::from("/p/a.cpp")]);
    session.index_everything();
    let view = session
        .view_of_the_rendering_now("/p/a.cpp")
        .expect("the file is readable");

    // **The call is the iterator alias**, not its element: `auto it = configMap.find(0)` declares a
    // `std::map<…>::const_iterator`, and the element is recovered only where the reader dereferences it.
    let Known::Yes(the_type) =
        session.type_of_the_expression(&view, &the_node(&view, "configMap.find(0)"))
    else {
        panic!("`configMap.find(0)` answers the iterator alias `find` returns");
    };
    assert_eq!(
        the_type.type_of, "std::map<std::string, std::string, int>::const_iterator",
        "a `const std::map<…>&`'s `find` returns its `const_iterator` alias"
    );

    // **And the use the report was about.** `it->second` is a `std::string`; before the fix the whole chain stopped
    // at `_Tree_const_iterator<_Scary_val>` and this was *"has no member `second`"*.
    let Known::Yes(second) = session.type_of_the_expression(&view, &the_node(&view, "it->second"))
    else {
        panic!("`it->second` is the element's second member");
    };
    assert_eq!(
        second.type_of, "std::string",
        "`it->second` on a `map<string, string>` is a `std::string`"
    );
}
