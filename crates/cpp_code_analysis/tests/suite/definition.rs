//! **What a "create the definition" edit would write**, and when there is nothing to write.
//!
//! The pieces come from two places on purpose: the class, the name and the return type from the summary, and the
//! parameter list and the trailing qualifiers from the declaration's own declarator — a definition must repeat
//! `(int w, int h)` as written, and `DeclFact` does not hold a parameter list at all.

use cpp_code_analysis::definition::MissingDefinition;
use cpp_code_analysis::file::coordinates::FileOffset;
use cpp_code_analysis::{
    CompilerConfig, FileView, Known, MemoryFiles, OpenDocuments, Session, SessionFiles, WatchFilter,
};

fn session_of(files: &[(&str, &str)]) -> Session<MemoryFiles> {
    let mut memory = MemoryFiles::new();
    let mut paths = Vec::new();
    for (path, text) in files {
        memory = memory.with_file(*path, *text);
        paths.push(std::path::PathBuf::from(path));
    }
    let providers = SessionFiles::new(OpenDocuments::new(), memory);
    let mut session = Session::with_config(
        "/p",
        providers,
        WatchFilter::new("/p"),
        CompilerConfig::default(),
    );
    session.add_project_files(paths.clone());
    for path in &paths {
        session.load(path);
        session.want_cooked_reading(path);
    }
    session.index_everything();
    session
}

/// The definition the session would write for the cursor placed on `needle` in `path`.
fn written(session: &Session<MemoryFiles>, path: &str, needle: &str) -> Option<MissingDefinition> {
    let path = std::path::Path::new(path);
    let view: FileView = session.view(path)?;
    let at = view.written_text()?.find(needle)?;
    let reading = view.reading_offset_of(FileOffset::new(at))?;
    session.missing_definition_at(&view, reading)
}

const SHAPE: &str = "\
struct Shape {
    virtual double area() const;
    void noop();
    void draw(int w, int h) noexcept;
    Shape(int x);
};
";

/// **A declared member with no definition** gives the whole line: return type, qualified name, parameters, qualifiers.
#[test]
fn a_missing_definition_is_written_with_its_qualifiers() {
    let session = session_of(&[("/p/shape.h", SHAPE)]);
    let found = written(&session, "/p/shape.h", "area").expect("`area` has no definition");
    assert_eq!(found.class, "Shape");
    assert_eq!(found.qualified_name, "Shape::area");
    assert_eq!(found.returns.as_deref(), Some("double"));
    assert_eq!(found.parameters, "()");
    assert_eq!(found.qualifiers, " const");
    assert_eq!(found.text(), "double Shape::area() const\n{\n}");
}

/// **The parameter list is copied as written**, names and all.
#[test]
fn the_parameters_are_copied_as_written() {
    let session = session_of(&[("/p/shape.h", SHAPE)]);
    let found = written(&session, "/p/shape.h", "draw").expect("`draw` has no definition");
    assert_eq!(found.parameters, "(int w, int h)");
    assert_eq!(found.qualifiers, " noexcept");
    assert_eq!(
        found.text(),
        "void Shape::draw(int w, int h) noexcept\n{\n}"
    );
}

/// **A constructor has no return type**, and its qualified name repeats the class's.
#[test]
fn a_constructor_definition_has_no_return_type() {
    let session = session_of(&[("/p/shape.h", SHAPE)]);
    let found =
        written(&session, "/p/shape.h", "Shape(int").expect("the constructor has no definition");
    assert_eq!(found.returns, None);
    assert_eq!(found.qualified_name, "Shape::Shape");
    assert_eq!(found.text(), "Shape::Shape(int x)\n{\n}");
}

/// **A member defined in the same file** is not offered again — the edit would duplicate a definition.
#[test]
fn a_member_defined_in_the_class_is_not_offered() {
    let session = session_of(&[("/p/shape.h", "struct Shape {\n    void noop() { }\n};\n")]);
    assert!(
        written(&session, "/p/shape.h", "noop").is_none(),
        "`noop` already has a body"
    );
}

/// **A member defined in another file** is not offered either — the index knows it.
#[test]
fn a_member_defined_in_a_cpp_is_not_offered() {
    let session = session_of(&[
        ("/p/shape.h", "struct Shape {\n    void noop();\n};\n"),
        (
            "/p/shape.cpp",
            "#include \"shape.h\"\nvoid Shape::noop() { }\n",
        ),
    ]);
    assert!(
        written(&session, "/p/shape.h", "noop").is_none(),
        "the `.cpp` defines it"
    );
}

/// **A pure virtual is not offered**: its body belongs to a derived class, not to the class declaring it.
#[test]
fn a_pure_virtual_is_not_offered() {
    let session = session_of(&[(
        "/p/shape.h",
        "struct Shape {\n    virtual double area() const = 0;\n};\n",
    )]);
    assert!(
        written(&session, "/p/shape.h", "area").is_none(),
        "a pure virtual is `= 0`"
    );
}

/// **A free function** is not a class member: the edit is about the declaration/definition split a class makes.
#[test]
fn a_free_function_is_not_offered() {
    let session = session_of(&[("/p/a.cpp", "void run();\n")]);
    assert!(
        written(&session, "/p/a.cpp", "run").is_none(),
        "`run` is not a member"
    );
}
/// **A template class's member is flagged**: its definition belongs in the header, and the edit says so.
#[test]
fn a_template_class_is_marked_as_one() {
    let session = session_of(&[(
        "/p/box.h",
        "template <class T>\nstruct Box {\n    void put(T value);\n};\n",
    )]);
    let found = written(&session, "/p/box.h", "put").expect("`put` has no definition");
    assert!(found.is_a_template, "the class has a template parameter");
    assert_eq!(found.text(), "void Box::put(T value)\n{\n}");

    let plain = session_of(&[(
        "/p/plain.h",
        "struct Plain {\n    void put(int value);\n};\n",
    )]);
    let found = written(&plain, "/p/plain.h", "put").expect("`put` has no definition");
    assert!(!found.is_a_template);
}

/// **The pure virtual functions a derived class still has to implement**, with the base's own spelling.
#[test]
fn the_pure_virtuals_of_a_class_are_listed() {
    let session = session_of(&[(
        "/p/shapes.h",
        "struct Shape {\n    virtual void draw(int w) const = 0;\n    virtual double area() = 0;\n};\nstruct Circle : Shape {\n    void draw(int w) const override;\n};\n",
    )]);
    let view = session.view("/p/shapes.h").expect("the header is cooked");
    let missing: Vec<String> = session
        .pure_virtuals_of(&view, "Circle")
        .into_iter()
        .map(|found| found.text())
        .collect();
    assert_eq!(
        missing,
        ["double Circle::area()\n{\n}"],
        "`draw` is overridden; `area` is not, and its parameters come from `Shape`"
    );
}

/// **A C enumerator is an ordinary name in the file's enclosing scope**, even when the enum is declared in another
/// header. `EVENT_BUFADD` in `auevents_enum.generated.h` is `auto_event`'s first member; a `.c` file that includes
/// `autocmd_defs.h` names it unqualified, and a jump has to find it.
#[test]
fn a_c_enumerator_from_an_included_header_is_visible() {
    let session = session_of(&[
        (
            "/p/events.h",
            "typedef enum auto_event { EVENT_BUFADD = 0, EVENT_BUFCREATE = 1 } event_T;\n",
        ),
        (
            "/p/use.c",
            "#include \"events.h\"\nint f(void) { return EVENT_BUFADD; }\n",
        ),
    ]);
    let view = session.view("/p/use.c").expect("the caller is cooked");
    let at = view
        .written_text()
        .and_then(|text| text.find("EVENT_BUFADD"))
        .expect("the fixture names the enumerator");
    let reading = view
        .reading_offset_of(FileOffset::new(at))
        .expect("the name is in the rendering");
    match session.definition(&view, reading) {
        Known::Yes(found) => {
            let fact = session
                .definition_fact(&found)
                .expect("the answer resolves through the index");
            let file = session
                .definition_path(&found)
                .expect("the answer names a file the index holds");
            assert_eq!(fact.name, "EVENT_BUFADD");
            assert!(
                file.ends_with("events.h"),
                "the enumerator's declaration is the header's: {file:?}"
            );
        }
        other => panic!("the enumerator was not found: {other:?}"),
    }
}
