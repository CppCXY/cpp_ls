//! **Types as the index stores them** — as values, not as handles into an arena.
//!
//! A declaration's type used to be an interned handle into a `TypeStore`, resolved through the index that owned
//! the store. That arena is gone: a fact now carries the immutable [`ComputedType`] the builder lowered
//! from the declaration's own syntax, so a fact is meaningful wherever it travels — a summary, a cooked reading, a
//! query's display copy, or a decoded cache record — without a process-local id beside it.
//!
//! ```text
//!   a declaration's syntax  ->  Type (the parser's shape)  ->  ComputedType (the value a fact carries)
//! ```
//!
//! There is no `TypeId`, no interning and no source-spelling side table. Display is
//! [`ComputedType`]'s own `Display`, which is canonical: the written alias `short int` displays as `short`, and a
//! `struct` tag displays on the type that carries it.
//!
//! The design and the migration order are in `docs/type-system-redesign.md`.

pub mod compute;
pub use compute::{ComputedType, FunctionType, GenericType, PrimaryType, QualifiedType};
