extern crate troupekit_kit as troupekit;
use troupekit::agent;

/// Lists itself.
#[agent(model = "fake/m", delegates = [lead])]
fn lead() {}

fn main() {}
