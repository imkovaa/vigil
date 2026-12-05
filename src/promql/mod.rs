//! Sous-ensemble de PromQL.

pub mod eval;
pub mod parser;

pub use eval::{instant, range, Value};
pub use parser::{parse, Expr};
