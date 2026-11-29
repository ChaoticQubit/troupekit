use troupekit_local::Flow;

#[path = "../build/plan.rs"]
mod build_plan_src;

mod build_plan;
mod cache;
mod catalog;
mod chat;
#[cfg(feature = "embed")]
mod embed;
mod gbnf;
#[cfg(feature = "llama")]
mod llama;
mod model;
mod pooling;
#[path = "../src/llama/pooling.rs"]
mod pooling_src;
mod sha256;
mod text;
#[path = "../src/llama/text.rs"]
mod text_src;
mod tools;
mod width;
#[path = "../src/llama/width.rs"]
mod width_src;
