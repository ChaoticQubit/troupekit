//! The `#[agent]` and `#[tool]` attribute macros of Troupekit.
//!
//! The expansions name paths under `::troupekit`, so use the macros through
//! the `troupekit` crate (`use troupekit::prelude::*;`), never by depending
//! on this crate directly. It has no features and needs no other crate at
//! compile time.
//!
//! # Examples
//!
//! The example below needs the `troupekit` crate, so it is shown as text
//! here; the `course_tools` example of `troupekit` compiles the same
//! pattern.
//!
//! ```text
//! use troupekit::prelude::*;
//!
//! /// Looks up the status of one order.
//! #[tool]
//! fn order_status(order: String) -> Result<String, String> {
//!     Ok(format!("order {order} has shipped"))
//! }
//!
//! /// You answer questions about orders. Use the tool for every order.
//! #[agent(model = "anthropic/claude-haiku-5-5", tools = [order_status])]
//! fn shop_helper() {}
//! ```

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/logo-mark.svg",
    html_favicon_url = "https://raw.githubusercontent.com/ChaoticQubit/troupekit/main/assets/brand/favicon.svg"
)]

use proc_macro::TokenStream;

mod agent;
mod args;
mod doc;
mod item;
#[cfg(test)]
mod lex;
mod lit;
mod schema;
mod tokens;
mod tool;

/// Turns a fn into a tool value.
///
/// `#[tool] async fn add(a: i64, b: i64)` makes `add` a unit struct
/// implementing `Tool`; the doc comment is the description, the arguments
/// the schema, and the body stays callable as `add::invoke(..)`. An
/// imported `add` turns a `let add` binding into a unit-struct pattern:
/// rename the binding or use the tool by path. Keys: `name`,
/// `description`, `crate`. A const, unsafe or extern fn is refused with a
/// compile error.
///
/// # Examples
///
/// ```text
/// use troupekit::prelude::*;
///
/// /// Adds two numbers.
/// #[tool]
/// fn add(a: i64, b: i64) -> i64 {
///     a + b
/// }
/// ```
#[proc_macro_attribute]
pub fn tool(attr: TokenStream, item: TokenStream) -> TokenStream {
    let mut source = tokens::Source::new();
    let attr = source.add(attr);
    let item = source.add(item);
    match tool::parse_tool(&attr, &item) {
        Ok(parsed) => tokens::emit(&tool::expand_tool(&parsed), &source),
        Err(error) => tokens::emit_error(&error, &source),
    }
}

/// Derives `JsonSchema` for a struct with named fields: the tool argument
/// schema models read, with doc comments as descriptions and
/// `#[schema(length(..), range(..))]` bounds. Reads serde's
/// `deny_unknown_fields` and `default`; `#[schema(crate = "..")]` sets the path.
#[proc_macro_derive(JsonSchema, attributes(schema))]
pub fn json_schema(item: TokenStream) -> TokenStream {
    let mut source = tokens::Source::new();
    let item = source.add(item);
    match schema::parse_schema(&item) {
        Ok(parsed) => tokens::emit(&schema::expand_schema(&parsed), &source),
        Err(error) => tokens::emit_error(&error, &source),
    }
}

/// Turns `fn calc() {}` into a fn returning a configured `Agent`: the doc
/// comment becomes the instructions and the fn name, `_` read as `-`,
/// the agent name. Keys such as `model`, `tools = [add]` and `evals`
/// map to the builder methods of the same name; `cache = "off"`, `"local"`,
/// `"provider"` or `"both"` calls `cache_mode` with that `CacheMode`.
#[proc_macro_attribute]
pub fn agent(attr: TokenStream, item: TokenStream) -> TokenStream {
    let mut source = tokens::Source::new();
    let attr = source.add(attr);
    let item = source.add(item);
    match agent::parse_agent(&attr, &item) {
        Ok(parsed) => tokens::emit(&agent::expand_agent(&parsed), &source),
        Err(error) => tokens::emit_error(&error, &source),
    }
}
