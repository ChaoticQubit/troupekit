use crate::agent::Agent;
use crate::error::KitError;
use crate::graph::{Graph, Node};
use toml::{Table, Value as Toml};
use troupekit_graph::patterns;

#[path = "crew.rs"]
mod crew;
#[path = "handoff.rs"]
mod handoff;
#[path = "team.rs"]
mod team;

pub use crew::{Crew, Task};
pub use handoff::Handoff;
pub use team::Team;

/// A team, crew or handoff a builder made: its pattern TOML table, which
/// `patterns::compile` lowers to the same flow a pattern file gives, the
/// state key that holds the answer, whether the run must end with `done`
/// true (team mode `tasks`), whether it has a human node and whether a
/// run can end without its answer (a crew whose last task has `when`).
#[derive(Clone, Debug)]
pub(crate) struct Pattern {
    pub(crate) table: Table,
    pub(crate) answer: &'static str,
    pub(crate) tasks: bool,
    pub(crate) human: bool,
    pub(crate) nullable: bool,
}

impl Pattern {
    /// Returns the pattern TOML text a pattern file with the same content
    /// holds. Fails when the table does not serialize.
    pub(crate) fn text(&self, owner: &str) -> Result<String, KitError> {
        toml::to_string(&self.table)
            .map_err(|e| KitError::config(owner, format!("pattern does not serialize: {e}")))
    }

    /// Compiles the pattern into its flow table, named `name`, with
    /// `retries` as the run's budget for transient node failures. Fails
    /// with the pattern error naming the field.
    pub(crate) fn flow_table(
        &self,
        owner: &str,
        name: &str,
        retries: u32,
    ) -> Result<Table, KitError> {
        let mut table = patterns::compile(owner, &self.text(owner)?)?;
        assert!(
            !table.contains_key("max_retries"),
            "patterns leave retries to the builder"
        );
        table.insert("name".into(), Toml::String(name.into()));
        table.insert("max_retries".into(), Toml::Integer(i64::from(retries)));
        Ok(table)
    }
}

/// Returns `base`, a graph holding the builder's settings, as a graph
/// that runs `pattern` over `agents`, one agent node per agent. The agents
/// are checked, named and registered by `Graph::build` like any agent
/// node, and `mixed_privacy` is checked there too.
pub(crate) fn graph(base: Graph, agents: Vec<Agent>, pattern: Pattern) -> Graph {
    assert!(!agents.is_empty(), "a pattern has at least one agent");
    assert!(
        base.nodes.is_empty() && base.pattern.is_none(),
        "the base holds settings only"
    );
    let mut graph = base;
    graph.nodes = agents
        .into_iter()
        .enumerate()
        .map(|(i, a)| (format!("pattern-agent-{i}"), Node::Agent(Box::new(a))))
        .collect();
    graph.pattern = Some(Box::new(pattern));
    graph
}

/// Names the first agent node of pattern graph `graph` that is not private
/// when another one is: a pattern with a private agent takes only private
/// agents, so no private text reaches a cloud model through a teammate.
/// Returns the message, or `None` when the agents agree.
pub(crate) fn mixed_privacy(graph: &Graph) -> Option<String> {
    let agents: Vec<&Agent> = graph
        .nodes
        .iter()
        .filter_map(|(_, n)| match n {
            Node::Agent(a) => Some(a.as_ref()),
            _ => None,
        })
        .collect();
    if !agents.iter().any(|a| a.route.private) {
        return None;
    }
    agents.iter().find(|a| !a.route.private).map(|open| {
        format!(
            "agent `{}` is not private: a pattern with a private agent takes only private agents",
            open.name()
        )
    })
}

/// Returns the TOML string array of `names`, in order.
/// Used for member, context and allow lists.
/// Read only.
pub(crate) fn strings<S: AsRef<str>>(names: &[S]) -> Toml {
    Toml::Array(
        names
            .iter()
            .map(|n| Toml::String(n.as_ref().into()))
            .collect(),
    )
}

/// Returns the pattern file table `{ name, <key> = body }`.
/// One pattern per table, as `patterns::compile` requires.
/// Read only.
pub(crate) fn file(name: &str, key: &str, body: Table) -> Table {
    let mut table = Table::new();
    table.insert("name".into(), Toml::String(name.into()));
    table.insert(key.into(), Toml::Table(body));
    table
}

/// Adds the graph settings every pattern builder takes, forwarded to the
/// builder's `graph` field so bounds and validation are the `Graph`'s:
/// `limits`, `ledger`, `checkpoints`, `laws`, `law` and `auto_laws`.
macro_rules! graph_settings {
    () => {
        /// Sets the spend limits for the whole run, members included.
        /// Defaults to `Limits::default()`, no limit.
        /// Returns the builder.
        pub fn limits(mut self, limits: troupekit_agent::Limits) -> Self {
            self.graph = self.graph.limits(limits);
            self
        }

        /// Sets the usage ledger that period limits and route spend count
        /// in, as `Graph::ledger` does. Defaults to the graph's default.
        /// Returns the builder.
        pub fn ledger(mut self, ledger: std::sync::Arc<dyn troupekit_agent::UsageLedger>) -> Self {
            self.graph = self.graph.ledger(ledger);
            self
        }

        /// Sets where runs keep their checkpoints, as `Graph::checkpoints`
        /// does. Defaults to memory storage with history.
        /// Returns the builder.
        pub fn checkpoints(mut self, storage: crate::storage::Storage) -> Self {
            self.graph = self.graph.checkpoints(storage);
            self
        }

        /// Adds a `.bend` law file, checked at `build` like a graph's.
        /// 0.5 stores laws; no run proves them yet.
        /// Returns the builder.
        pub fn laws(mut self, path: impl AsRef<std::path::Path>) -> Self {
            self.graph = self.graph.laws(path);
            self
        }

        /// Adds one inline law, checked at `build` like a graph's.
        /// 0.5 stores laws; no run proves them yet.
        /// Returns the builder.
        pub fn law(mut self, law: impl Into<String>) -> Self {
            self.graph = self.graph.law(law);
            self
        }

        /// Asks for laws derived from the code as well. Defaults to `true`.
        /// 0.5 records the choice only.
        /// Returns the builder.
        pub fn auto_laws(mut self, on: bool) -> Self {
            self.graph = self.graph.auto_laws(on);
            self
        }
    };
}
pub(crate) use graph_settings;

#[cfg(test)]
mod tests {
    use super::*;

    /// Compiles pattern `text` the way a pattern file is compiled.
    /// Panics with the pattern error, which a test reports.
    /// Returns the flow table.
    fn compiled(text: &str) -> Table {
        patterns::compile("example.toml", text).unwrap()
    }

    #[test]
    fn kit_and_toml_compile_to_the_same_table() {
        let a = |name: &str| Agent::new(name);
        let report = Crew::sequential()
            .task(
                Task::new(
                    "research",
                    a("researcher"),
                    "Collect facts about the topic in the input.",
                )
                .expected_output("A short list of facts."),
            )
            .task(
                Task::new(
                    "fact_check",
                    a("checker"),
                    "Check each fact and mark the ones you cannot confirm.",
                )
                .context(["research"])
                .run_async(true),
            )
            .task(
                Task::new(
                    "write",
                    a("writer"),
                    "Write a short report from the checked facts.",
                )
                .expected_output("Three to five sentences.")
                .context(["research", "fact_check"]),
            );
        let mut crew = report.pattern().table;
        crew.insert("name".into(), Toml::String("report".into()));
        let crew = toml::to_string(&crew).unwrap();
        assert_eq!(
            compiled(&crew),
            compiled(include_str!("../../troupekit/examples/teams/report.toml"))
        );

        let triage = Team::route(a("triage-lead"))
            .member(a("billing"))
            .member(a("tech"))
            .approve("billing");
        let pattern = triage.pattern();
        assert_eq!(pattern.answer, "output");
        assert!(pattern.human && !pattern.tasks);
        let mut team = pattern.table;
        team.insert("name".into(), Toml::String("triage".into()));
        let team = toml::to_string(&team).unwrap();
        assert_eq!(
            compiled(&team),
            compiled(include_str!("../../troupekit/examples/teams/triage.toml"))
        );

        let front = a("desk");
        let handoff = Handoff::new(front.clone())
            .allow(front, [a("billing"), a("tech")])
            .max_handoffs(3)
            .receipts(false);
        let text = "name = \"desk\"\n[handoff]\nstart = \"desk\"\nmax_handoffs = 3\nreceipts = false\n[handoff.allow]\ndesk = [\"billing\", \"tech\"]\n";
        assert_eq!(
            compiled(&handoff.pattern().text("desk").unwrap()),
            compiled(text)
        );
    }
}
