//! **Types as the index stores them** — as values, not as handles into an arena.
//!
//! A declaration's type used to be an interned handle into a `TypeStore`, resolved through the index that owned
//! the store. That arena is gone: a fact now carries the immutable [`ComputedType`] the builder lowered
//! from the declaration's own syntax, so a fact is meaningful wherever it travels — a summary, a cooked reading, a
//! query's display copy, or a decoded cache record — without a process-local id beside it.
//!
//! ```text
//!   a declaration's syntax  ->  ComputedType (the one type definition, built at the parser boundary)
//! ```
//!
//! There is no `TypeId`, no interning, no source-spelling side table, and no second type enum. Display is
//! [`ComputedType`]'s own `Display`, which is canonical: the written alias `short int` displays as `short`, and a
//! `struct` tag displays on the type that carries it. The semantic questions (`convertible_to`, `decay`,
//! `class_name`, `qualifiers`, `substituted`, …) live on [`ComputedType`] in [`semantics`].
//!
//! The design and the migration order are in `docs/type-system-redesign.md`.

pub mod compute;
pub mod semantics;
pub use compute::{
    ArrayExtent, ComputedType, FunctionType, GenericType, PrimaryType, QualifiedType,
};
pub use semantics::{Qualifiers, RecordTag};
