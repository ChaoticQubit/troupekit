extern crate troupekit_kit as troupekit;
use troupekit::agent;

struct Team;

impl Team {
    /// Lists itself.
    #[agent(model = "fake/m", delegates = [Self::lead])]
    fn lead() {}
}

fn main() {}
