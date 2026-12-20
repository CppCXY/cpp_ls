//! **One view's syntax, read once** — the inventory every inlay and concept query shares.
//!
//! The inlay features used to walk the tree once each, the concept query walked it again per overload question, and
//! the declaration-shape table was created per request by whichever entry point happened to need one. All of those
//! are functions of **one tree**, and a `FileView` owns exactly one tree — so the view is where they belong.
//!
//! [`SyntaxAnalysis`] is built lazily, the first time a feature asks the view for it, and answers every later
//! feature of the same view: the node buckets an inlay answer needs, the concepts a tree declares, and the
//! [`ShapeTable`] a declaration question reads. A request that asks three inlay questions walks the tree once; a
//! query that asks for two member lists shares one shape table.
//!
//! The node handles are red-rowan pointers and ranges, so a bucket of a hundred thousand nodes is a few megabytes of
//! 32-byte entries — cheaper than a second pass, which is the whole trade. The analysis is **not** `Send` (neither is
//! a view), and a cached view is rebuilt per request; what it saves is the repeated work *within* one view's life,
//! which is every consumer of the same request.

use std::collections::HashMap;

use cpp_parser::CppAstNode;
use cpp_parser::CppEnumDef;
use cpp_parser::CppNameExpr;
use cpp_parser::CppSyntaxKind;
use cpp_parser::CppSyntaxNode;
use cpp_parser::SourceRange;

use crate::sema::declarations::ShapeTable;

/// **One view's syntax, read once** — see the module's note.
pub struct SyntaxAnalysis {
    /// **The declaration table every query of this view shares.** A `ShapeTable` is a function of one tree, and this
    /// is that tree: an entry point that would have built its own hands out this one instead.
    shapes: ShapeTable,
    /// [`crate::inlay::type_hints`]'s nodes, in document order.
    type_nodes: Vec<CppSyntaxNode>,
    /// A lambda expression.
    lambdas: Vec<CppSyntaxNode>,
    /// An enumeration — `CppEnumDef::can_cast`, so a scoped `enum class` (one `BuiltinType` specifier) is here too.
    enums: Vec<CppSyntaxNode>,
    /// A braced initialisation.
    braced: Vec<CppSyntaxNode>,
    /// A node whose closing brace a hint can label: namespaces, classes, enums, functions.
    closing: Vec<CppSyntaxNode>,
    /// A call expression — parameter names, template arguments and conversions are asked at these.
    calls: Vec<CppSyntaxNode>,
    /// **An Ascend C/CUDA kernel launch** — `kernel<<<blockDim, l2ctrl, stream>>>(args)`. The triple-chevron
    /// configuration and the argument list are its two `ArgumentList` children; `parameter_hints` only looks at
    /// `CallExpr`, so the launch has its own bucket.
    launches: Vec<CppSyntaxNode>,
    /// **The concepts this tree declares, by qualified name.** `n::A` is keyed whole, which is how the index files
    /// it; a composed concept therefore resolves without a second walk per name it mentions.
    concepts: HashMap<String, CppSyntaxNode>,
}

impl SyntaxAnalysis {
    /// **One pass over the view's tree**, filling every bucket.
    pub fn of(root: &CppSyntaxNode) -> Self {
        let mut analysis = SyntaxAnalysis {
            shapes: ShapeTable::new(),
            type_nodes: Vec::new(),
            lambdas: Vec::new(),
            enums: Vec::new(),
            braced: Vec::new(),
            closing: Vec::new(),
            calls: Vec::new(),
            launches: Vec::new(),
            concepts: HashMap::new(),
        };
        for node in root.descendants() {
            let kind = CppSyntaxKind::from(node.kind());
            if matches!(
                kind,
                CppSyntaxKind::InitDeclarator
                    | CppSyntaxKind::StructuredBinding
                    | CppSyntaxKind::LambdaExpr
                    | CppSyntaxKind::Declaration
                    | CppSyntaxKind::FunctionDef
            ) {
                analysis.type_nodes.push(node.clone());
            }
            if matches!(kind, CppSyntaxKind::LambdaExpr) {
                analysis.lambdas.push(node.clone());
            }
            if CppEnumDef::can_cast(kind) {
                analysis.enums.push(node.clone());
            }
            if matches!(kind, CppSyntaxKind::InitListExpr) {
                analysis.braced.push(node.clone());
            }
            if matches!(
                kind,
                CppSyntaxKind::NamespaceDecl
                    | CppSyntaxKind::ClassDef
                    | CppSyntaxKind::StructDef
                    | CppSyntaxKind::UnionDef
                    | CppSyntaxKind::EnumDef
                    | CppSyntaxKind::EnumClassDef
                    | CppSyntaxKind::Declaration
                    | CppSyntaxKind::FunctionDef
            ) {
                analysis.closing.push(node.clone());
            }
            if matches!(kind, CppSyntaxKind::CallExpr) {
                analysis.calls.push(node.clone());
            }
            if matches!(kind, CppSyntaxKind::CudaLaunchExpr) {
                analysis.launches.push(node.clone());
            }
            if matches!(kind, CppSyntaxKind::ConceptDecl)
                && let Some(name) = node.children().find_map(CppNameExpr::cast)
            {
                // **The first declaration of a name wins**, which is the rule the walk this replaces used.
                analysis
                    .concepts
                    .entry(name.get_qualified_name())
                    .or_insert_with(|| node.clone());
            }
        }
        analysis
    }

    /// **The declaration table this view's queries share.**
    pub fn shapes(&self) -> &ShapeTable {
        &self.shapes
    }

    /// The nodes the type-shaped inlay features read.
    pub fn type_nodes(&self) -> &[CppSyntaxNode] {
        &self.type_nodes
    }

    /// The lambdas a parameter hint can be drawn on.
    pub fn lambdas(&self) -> &[CppSyntaxNode] {
        &self.lambdas
    }

    /// The enumerations an enumerator-value hint can be drawn on.
    pub fn enums(&self) -> &[CppSyntaxNode] {
        &self.enums
    }

    /// The braced initialisations a constructor hint can be drawn on.
    pub fn braced(&self) -> &[CppSyntaxNode] {
        &self.braced
    }

    /// The nodes a closing-brace hint can label.
    pub fn closing(&self) -> &[CppSyntaxNode] {
        &self.closing
    }

    /// **The calls whose start is inside `range`** — the rule the old call scan stated: a call that begins above the
    /// visible area and ends inside it is still the call the reader is looking at.
    pub fn calls_in(&self, range: SourceRange) -> Vec<CppSyntaxNode> {
        self.calls
            .iter()
            .filter(|call| {
                let at = usize::from(call.text_range().start());
                at >= range.start_offset && at <= range.end_offset()
            })
            .cloned()
            .collect()
    }

    /// **The kernel launches whose start is inside `range`** — the same containment rule as [`Self::calls_in`].
    pub fn launches_in(&self, range: SourceRange) -> Vec<CppSyntaxNode> {
        self.launches
            .iter()
            .filter(|launch| {
                let at = usize::from(launch.text_range().start());
                at >= range.start_offset && at <= range.end_offset()
            })
            .cloned()
            .collect()
    }

    /// **The `ConceptDecl` a qualified name defines**, found without a walk.
    pub fn concept(&self, name: &str) -> Option<CppSyntaxNode> {
        self.concepts.get(name).cloned()
    }
}

impl std::fmt::Debug for SyntaxAnalysis {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyntaxAnalysis")
            .field("type_nodes", &self.type_nodes.len())
            .field("lambdas", &self.lambdas.len())
            .field("enums", &self.enums.len())
            .field("braced", &self.braced.len())
            .field("closing", &self.closing.len())
            .field("calls", &self.calls.len())
            .field("launches", &self.launches.len())
            .field("concepts", &self.concepts.len())
            .finish()
    }
}
