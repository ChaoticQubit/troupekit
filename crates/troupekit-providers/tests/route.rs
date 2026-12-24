use crate::common::{
    PLANTED_KEY, PLANTED_PROMPT, assert_failures, child_tracer, traced_and_logged,
};
use troupekit_providers::route::{NetworkMode, RouteError, RoutePolicy, Thermal};

const FULL: &str = r#"
name = "office"
default = "cloud"
order = ["local", "cloud"]
[[target]]
id = "local"
tiers = ["small"]
context_tokens = 4096
[[target]]
id = "cloud"
[network]
mode = "auto"
offline_after_failures = 1
retry_online_after_ms = 30000
[budget]
cloud_usd_per_day = 1.0
[device]
min_battery_percent = 20
max_thermal = "fair"
[fallback]
on_error = true
"#;

fn refused(text: &str) -> RouteError {
    RoutePolicy::parse("route.toml", text).unwrap_err()
}

fn assert_names(err: &RouteError, key: &str) {
    let text = err.to_string();
    assert!(text.contains("route.toml"), "no file in {text}");
    assert!(text.contains(key), "no key {key} in {text}");
}

#[test]
fn parses_full_policy() {
    let p = RoutePolicy::parse("route.toml", FULL).unwrap();
    assert_eq!(p.name(), "office");
    assert_eq!(p.default_target(), Some("cloud"));
    assert_eq!(p.order(), ["local", "cloud"]);
    assert_eq!(p.targets().len(), 2);
    let local = p.target("local").unwrap();
    assert_eq!(local.id(), "local");
    assert_eq!(local.tiers(), ["small"]);
    assert_eq!(local.context_tokens(), Some(4096));
    let cloud = p.target("cloud").unwrap();
    assert!(cloud.tiers().is_empty());
    assert_eq!(cloud.context_tokens(), None);
    assert!(p.target("other").is_none());
    assert_eq!(p.network().mode(), NetworkMode::Auto);
    assert_eq!(p.network().offline_after_failures(), 1);
    assert_eq!(p.network().retry_online_after_ms(), 30_000);
    assert_eq!(p.budget().cloud_usd_micros_per_day(), Some(1_000_000));
    assert_eq!(p.device().min_battery_percent(), Some(20));
    assert_eq!(p.device().max_thermal(), Some(Thermal::Fair));
    assert!(p.fallback().on_error());
    assert_eq!(p.tiers(), ["small"]);
}

#[test]
fn defaults_are_the_safe_values() {
    let p = RoutePolicy::parse(
        "route.toml",
        "name = \"min\"\n[[target]]\nid = \"b\"\n[[target]]\nid = \"a\"\n",
    )
    .unwrap();
    assert_eq!(p.default_target(), None);
    assert_eq!(p.order(), ["b", "a"]);
    assert_eq!(p.network().mode(), NetworkMode::Auto);
    assert_eq!(p.network().offline_after_failures(), 1);
    assert_eq!(p.network().retry_online_after_ms(), 30_000);
    assert_eq!(p.budget().cloud_usd_micros_per_day(), None);
    assert_eq!(p.device().min_battery_percent(), None);
    assert_eq!(p.device().max_thermal(), None);
    assert!(p.fallback().on_error());
    assert_eq!(RoutePolicy::MAX_TARGETS, 16);
    assert_eq!(RoutePolicy::MAX_BYTES, 64 * 1024);

    let partial = RoutePolicy::parse(
        "route.toml",
        "name = \"p\"\norder = [\"c\"]\n[[target]]\nid = \"a\"\n[[target]]\nid = \"c\"\n",
    )
    .unwrap();
    assert_eq!(partial.order(), ["c", "a"]);
}

#[test]
fn unknown_key_and_unknown_target_are_refused() {
    let unknown_top = refused("name = \"x\"\ncolour = 1\n[[target]]\nid = \"a\"\n");
    assert_names(&unknown_top, "colour");
    let unknown_nested = refused("name = \"x\"\n[[target]]\nid = \"a\"\n[network]\nspeed = 3\n");
    assert_names(&unknown_nested, "speed");
    let on_device_key = refused("name = \"x\"\n[[target]]\nid = \"a\"\non_device = true\n");
    assert_names(&on_device_key, "on_device");
    let bad_default = refused("name = \"x\"\ndefault = \"ghost\"\n[[target]]\nid = \"a\"\n");
    assert_names(&bad_default, "default");
    assert!(bad_default.to_string().contains("ghost"));
    let bad_order = refused("name = \"x\"\norder = [\"a\", \"ghost\"]\n[[target]]\nid = \"a\"\n");
    assert_names(&bad_order, "order");
    let repeated_order = refused("name = \"x\"\norder = [\"a\", \"a\"]\n[[target]]\nid = \"a\"\n");
    assert_names(&repeated_order, "order");
    let duplicate = refused("name = \"x\"\n[[target]]\nid = \"a\"\n[[target]]\nid = \"a\"\n");
    assert_names(&duplicate, "target");
    let bad_id = refused("name = \"x\"\n[[target]]\nid = \"A b\"\n");
    assert_names(&bad_id, "target.id");
    let bad_tier = refused("name = \"x\"\n[[target]]\nid = \"a\"\ntiers = [\"Big!\"]\n");
    let reserved = refused("name = \"x\"\n[[target]]\nid = \"a\"\ntiers = [\"private\"]\n");
    assert_names(&reserved, "tiers");
    assert_names(&bad_tier, "tiers");
    let bad_name = refused("name = \"\"\n[[target]]\nid = \"a\"\n");
    assert_names(&bad_name, "name");
    let no_target = refused("name = \"x\"\n");
    assert_names(&no_target, "target");
    let bad_thermal =
        refused("name = \"x\"\n[[target]]\nid = \"a\"\n[device]\nmax_thermal = \"hot\"\n");
    assert_names(&bad_thermal, "hot");
    let bad_mode = refused("name = \"x\"\n[[target]]\nid = \"a\"\n[network]\nmode = \"maybe\"\n");
    assert_names(&bad_mode, "maybe");
    let not_toml = refused("name = ");
    assert!(matches!(not_toml, RouteError::Parse { .. }));
    assert!(not_toml.to_string().contains("route.toml"));
}

#[test]
fn bounds_are_enforced() {
    let mut many = String::from("name = \"x\"\n");
    for i in 0..=RoutePolicy::MAX_TARGETS {
        many.push_str(&format!("[[target]]\nid = \"t{i}\"\n"));
    }
    assert_names(&refused(&many), "target");

    let mut huge = String::from("name = \"x\"\n[[target]]\nid = \"a\"\n");
    while huge.len() <= RoutePolicy::MAX_BYTES {
        huge.push_str("                                \n");
    }
    assert!(matches!(refused(&huge), RouteError::Invalid { .. }));
    assert!(refused(&huge).to_string().contains("route.toml"));

    let one = "name = \"x\"\n[[target]]\nid = \"a\"\n";
    let cases = [
        (
            "[[target]]\nid = \"b\"\ncontext_tokens = 0\n",
            "context_tokens",
        ),
        (
            "[network]\noffline_after_failures = 0\n",
            "offline_after_failures",
        ),
        (
            "[network]\noffline_after_failures = 1001\n",
            "offline_after_failures",
        ),
        (
            "[network]\nretry_online_after_ms = 0\n",
            "retry_online_after_ms",
        ),
        (
            "[network]\nretry_online_after_ms = 86400001\n",
            "retry_online_after_ms",
        ),
        ("[budget]\ncloud_usd_per_day = -1.0\n", "cloud_usd_per_day"),
        (
            "[budget]\ncloud_usd_per_day = 1000001.0\n",
            "cloud_usd_per_day",
        ),
        ("[budget]\ncloud_usd_per_day = nan\n", "cloud_usd_per_day"),
        (
            "[device]\nmin_battery_percent = 101\n",
            "min_battery_percent",
        ),
    ];
    for (extra, key) in cases {
        assert_names(&refused(&format!("{one}{extra}")), key);
    }

    let long_id = "a".repeat(RoutePolicy::MAX_ID_BYTES + 1);
    assert_names(
        &refused(&format!("name = \"x\"\n[[target]]\nid = \"{long_id}\"\n")),
        "target.id",
    );
    let ok_zero_budget = RoutePolicy::parse(
        "route.toml",
        &format!("{one}[budget]\ncloud_usd_per_day = 0\n"),
    )
    .unwrap();
    assert_eq!(ok_zero_budget.budget().cloud_usd_micros_per_day(), Some(0));
}

use std::sync::Arc;
use troupekit_core::clock::FixedClock;
use troupekit_providers::route::{
    BoundTarget, DeviceState, NetworkProbe, NetworkState, PassiveProbe, RoutePlan, RouteTags,
    Signals, decide,
};

const OFFICE: &str = r#"
name = "office"
default = "cloud"
order = ["local", "cloud", "phone"]
[[target]]
id = "local"
tiers = ["small"]
context_tokens = 4096
[[target]]
id = "cloud"
tiers = ["large"]
[[target]]
id = "phone"
tiers = ["small"]
context_tokens = 100000
[budget]
cloud_usd_per_day = 1.0
[device]
min_battery_percent = 20
max_thermal = "fair"
"#;

fn office() -> RoutePolicy {
    RoutePolicy::parse("office.toml", OFFICE).unwrap()
}

fn bound() -> Vec<BoundTarget> {
    vec![
        BoundTarget::on_device("local"),
        BoundTarget::remote("cloud"),
        BoundTarget::on_device("phone"),
    ]
}

fn ids(plan: &RoutePlan) -> Vec<&str> {
    plan.targets().iter().map(|t| t.id()).collect()
}

#[test]
fn offline_plans_only_local() {
    let signals = Signals::default().with_online(Some(false));
    let plan = decide(&office(), &bound(), &RouteTags::default(), &signals);
    assert_eq!(ids(&plan), ["local", "phone"]);
    assert!(plan.targets().iter().all(|t| t.is_on_device()));
    let online = decide(
        &office(),
        &bound(),
        &RouteTags::default(),
        &Signals::default().with_online(Some(true)),
    );
    assert_eq!(ids(&online), ["cloud", "local", "phone"]);
    let unknown = decide(
        &office(),
        &bound(),
        &RouteTags::default(),
        &Signals::default(),
    );
    assert_eq!(ids(&unknown), ["cloud", "local", "phone"]);
}

#[test]
fn private_plans_only_on_device_even_when_online() {
    let tags = RouteTags::default().with_private(true);
    let signals = Signals::default().with_online(Some(true));
    let plan = decide(&office(), &bound(), &tags, &signals);
    assert_eq!(ids(&plan), ["local", "phone"]);
    plan.assert_lawful(&tags);
}

#[test]
fn tier_selects_listed_targets() {
    let small = decide(
        &office(),
        &bound(),
        &RouteTags::default().with_tier("small"),
        &Signals::default(),
    );
    assert_eq!(ids(&small), ["local", "phone"]);
    let large = decide(
        &office(),
        &bound(),
        &RouteTags::default().with_tier("large"),
        &Signals::default(),
    );
    assert_eq!(ids(&large), ["cloud"]);
    let none = decide(
        &office(),
        &bound(),
        &RouteTags::default().with_tier("huge"),
        &Signals::default(),
    );
    assert!(none.is_empty());
    assert!(none.reason().contains("tier"));
}

#[test]
fn oversized_prompt_skips_local() {
    let signals = Signals::default()
        .with_prompt_tokens(4000)
        .with_max_tokens(200);
    let plan = decide(&office(), &bound(), &RouteTags::default(), &signals);
    assert_eq!(ids(&plan), ["cloud", "phone"]);
    let fits = Signals::default()
        .with_prompt_tokens(3896)
        .with_max_tokens(200);
    let plan = decide(&office(), &bound(), &RouteTags::default(), &fits);
    assert_eq!(ids(&plan), ["cloud", "local", "phone"]);
}

#[test]
fn low_battery_skips_local() {
    let low = Signals::default().with_battery_percent(Some(19));
    let plan = decide(&office(), &bound(), &RouteTags::default(), &low);
    assert_eq!(ids(&plan), ["cloud"]);
    let ok = Signals::default().with_battery_percent(Some(20));
    assert_eq!(
        ids(&decide(&office(), &bound(), &RouteTags::default(), &ok)),
        ["cloud", "local", "phone"]
    );
    let hot = Signals::default().with_thermal(Some(Thermal::Serious));
    assert_eq!(
        ids(&decide(&office(), &bound(), &RouteTags::default(), &hot)),
        ["cloud"]
    );
    let fair = Signals::default().with_thermal(Some(Thermal::Fair));
    assert_eq!(
        ids(&decide(&office(), &bound(), &RouteTags::default(), &fair)),
        ["cloud", "local", "phone"]
    );

    let device = DeviceState::new();
    assert_eq!(device.battery_percent(), None);
    assert_eq!(device.thermal(), None);
    device.set_battery_percent(Some(55));
    device.set_thermal(Some(Thermal::Critical));
    let shared = device.clone();
    assert_eq!(shared.battery_percent(), Some(55));
    assert_eq!(shared.thermal(), Some(Thermal::Critical));
    device.set_battery_percent(None);
    assert_eq!(shared.battery_percent(), None);
}

#[test]
fn exhausted_budget_skips_cloud() {
    let spent = Signals::default().with_cloud_spent_today_usd_micros(1_000_000);
    let plan = decide(&office(), &bound(), &RouteTags::default(), &spent);
    assert_eq!(ids(&plan), ["local", "phone"]);
    let under = Signals::default().with_cloud_spent_today_usd_micros(999_999);
    assert_eq!(
        ids(&decide(&office(), &bound(), &RouteTags::default(), &under)),
        ["cloud", "local", "phone"]
    );
}

#[test]
fn empty_plan_when_private_and_no_local_target() {
    let remote_only = vec![
        BoundTarget::remote("local"),
        BoundTarget::remote("cloud"),
        BoundTarget::remote("phone"),
    ];
    let tags = RouteTags::default().with_private(true);
    let plan = decide(&office(), &remote_only, &tags, &Signals::default());
    assert!(plan.is_empty());
    assert!(plan.reason().contains("private"));
    plan.assert_lawful(&tags);

    let unbound = decide(
        &office(),
        &[BoundTarget::remote("cloud")],
        &RouteTags::default().with_tier("small"),
        &Signals::default(),
    );
    assert!(unbound.is_empty());
}

#[test]
fn passive_probe_marks_offline_then_retries() {
    let policy = RoutePolicy::parse(
        "p.toml",
        "name = \"p\"\n[[target]]\nid = \"a\"\n[network]\noffline_after_failures = 2\nretry_online_after_ms = 1000\n",
    )
    .unwrap();
    let clock = Arc::new(FixedClock::new(5_000));
    let probe = PassiveProbe::new(policy.network()).with_clock(clock.clone());
    assert_eq!(probe.online(), None);
    probe.record_remote(true);
    assert_eq!(probe.online(), None);
    probe.record_remote(true);
    assert_eq!(probe.online(), Some(false));
    clock.advance(999);
    assert_eq!(probe.online(), Some(false));
    clock.advance(1);
    assert_eq!(probe.online(), None);
    probe.record_remote(true);
    assert_eq!(probe.online(), Some(false));
    clock.advance(1000);
    assert_eq!(probe.online(), None);
    probe.record_remote(false);
    assert_eq!(probe.online(), None);
    probe.record_remote(true);
    assert_eq!(probe.online(), None);

    let state = NetworkState::new();
    assert_eq!(state.online(), None);
    state.set(Some(false));
    let shared = state.clone();
    assert_eq!(shared.online(), Some(false));
    state.set(Some(true));
    assert_eq!(shared.online(), Some(true));
}

/// A clock that returns its scripted readings in order, so a test can
/// replay two failures whose clock samples arrive out of order.
struct ScriptedClock(std::sync::Mutex<std::collections::VecDeque<i64>>);

impl troupekit_core::clock::Clock for ScriptedClock {
    fn now_ms(&self) -> i64 {
        self.0
            .lock()
            .unwrap()
            .pop_front()
            .expect("clock script ran out")
    }
}

#[test]
fn older_failure_keeps_the_later_offline_start() {
    let policy = RoutePolicy::parse(
        "p.toml",
        "name = \"p\"\n[[target]]\nid = \"a\"\n[network]\noffline_after_failures = 1\nretry_online_after_ms = 1000\n",
    )
    .unwrap();
    let clock = Arc::new(ScriptedClock(std::sync::Mutex::new(
        [2_000, 1_000, 2_999, 3_000].into(),
    )));
    let probe = PassiveProbe::new(policy.network()).with_clock(clock);
    probe.record_remote(true);
    probe.record_remote(true);
    assert_eq!(
        probe.online(),
        Some(false),
        "the newer failure's delay holds"
    );
    assert_eq!(
        probe.online(),
        None,
        "the delay ends from the newer failure"
    );
}

#[test]
#[should_panic(expected = "private plan names a remote target")]
fn private_assert_fires_on_forged_plan() {
    let forged = RoutePlan::forged(vec![
        BoundTarget::on_device("local"),
        BoundTarget::remote("cloud"),
    ]);
    forged.assert_lawful(&RouteTags::default().with_private(true));
}

use async_trait::async_trait;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use troupekit_core::error::{ProviderError, ProviderErrorKind};
use troupekit_core::event::Usage;
use troupekit_core::message::{Message, Role};
use troupekit_providers::catalog::Price;
use troupekit_providers::model::Model;
use troupekit_providers::request::{CompletionRequest, CompletionResponse, Delta, StopReason};
use troupekit_providers::route::RoutedModel;

enum Step {
    Reply(u64),
    Fail(ProviderErrorKind),
    DeltaThenFail,
}

struct Scripted {
    id: String,
    script: Mutex<VecDeque<Step>>,
    calls: Arc<AtomicUsize>,
}

fn scripted(id: &str, steps: Vec<Step>) -> (Arc<dyn Model>, Arc<AtomicUsize>) {
    let calls = Arc::new(AtomicUsize::new(0));
    let model = Scripted {
        id: id.into(),
        script: Mutex::new(steps.into()),
        calls: calls.clone(),
    };
    (Arc::new(model), calls)
}

fn answer(text: &str, cost_usd_micros: u64) -> CompletionResponse {
    CompletionResponse {
        message: Message::text(Role::Assistant, text),
        usage: Usage {
            input_tokens: 10,
            output_tokens: 10,
            cost_usd_micros,
            ..Default::default()
        },
        stop: StopReason::EndTurn,
    }
}

impl Scripted {
    fn next(&self) -> Step {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .expect("script ran out")
    }
}

#[async_trait]
impl Model for Scripted {
    fn id(&self) -> &str {
        &self.id
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        match self.next() {
            Step::Reply(cost) => Ok(answer(&self.id, cost)),
            Step::Fail(kind) => Err(ProviderError::new(kind, "scripted failure")),
            Step::DeltaThenFail => Err(ProviderError::new(ProviderErrorKind::Server, "x")),
        }
    }

    async fn stream(
        &self,
        _: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        let text = Delta::TextDelta {
            text: self.id.clone(),
        };
        match self.next() {
            Step::Reply(cost) => {
                on_delta(&text);
                Ok(answer(&self.id, cost))
            }
            Step::Fail(kind) => Err(ProviderError::new(kind, "scripted failure")),
            Step::DeltaThenFail => {
                on_delta(&text);
                Err(ProviderError::new(ProviderErrorKind::Server, "mid-stream"))
            }
        }
    }
}

const PAIR: &str = r#"
name = "office"
default = "cloud"
order = ["local", "cloud"]
[[target]]
id = "local"
tiers = ["small"]
[[target]]
id = "cloud"
tiers = ["large"]
[budget]
cloud_usd_per_day = 1.0
"#;

fn pair_policy(extra: &str) -> RoutePolicy {
    RoutePolicy::parse("office.toml", &format!("{PAIR}{extra}")).unwrap()
}

fn price(input: u64, output: u64) -> Price {
    Price {
        input_usd_micros_per_mtok: input,
        output_usd_micros_per_mtok: output,
        verified: true,
        long_context: None,
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: None,
        cache_write_usd_micros_per_mtok: None,
    }
}

fn routed(policy: RoutePolicy, local: Arc<dyn Model>, cloud: Arc<dyn Model>) -> RoutedModel {
    RoutedModel::builder(policy)
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(1, 2))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .build()
        .unwrap()
}

fn text(reply: &CompletionResponse) -> String {
    reply.message.text_content()
}

fn req() -> CompletionRequest {
    CompletionRequest::user("hi", 16)
}

#[tokio::test]
async fn routes_by_plan_order() {
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, cloud_calls) = scripted("cloud", vec![Step::Reply(0)]);
    let model = routed(pair_policy(""), local, cloud);
    assert_eq!(model.id(), "route/office");
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 1);
    assert_eq!(local_calls.load(Ordering::SeqCst), 0);
    let small = model.view(RouteTags::default().with_tier("small"));
    assert_eq!(text(&small.complete(&req()).await.unwrap()), "local");
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn falls_back_on_error_when_allowed() {
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, _) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Server)]);
    let model = routed(pair_policy(""), local, cloud);
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "local");
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);

    let (local, local_calls) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Server)]);
    let strict = routed(pair_policy("[fallback]\non_error = false\n"), local, cloud);
    let err = strict.complete(&req()).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Server);
    assert_eq!(local_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn private_never_falls_back_to_remote() {
    let (local, local_calls) = scripted(
        "local",
        vec![
            Step::Fail(ProviderErrorKind::Server),
            Step::Fail(ProviderErrorKind::Network),
        ],
    );
    let (cloud, cloud_calls) = scripted("cloud", vec![]);
    let model = routed(pair_policy(""), local, cloud);
    let private = model.view(RouteTags::default().with_private(true));
    assert_eq!(private.id(), "route/office:private");
    assert!(private.complete(&req()).await.is_err());
    let relaxed = private.view(RouteTags::default());
    let err = relaxed
        .stream(&req(), &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Network);
    assert_eq!(local_calls.load(Ordering::SeqCst), 2);
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 0);

    let (cloud, cloud_calls) = scripted("cloud", vec![]);
    let remote_only = RoutedModel::builder(
        RoutePolicy::parse("r.toml", "name = \"r\"\n[[target]]\nid = \"cloud\"\n").unwrap(),
    )
    .remote("cloud", cloud, Price::FREE)
    .build()
    .unwrap()
    .view(RouteTags::default().with_private(true));
    let err = remote_only.complete(&req()).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Network);
    assert!(err.message.starts_with("no route: "));
    assert!(err.message.contains("private"));
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn no_switch_after_first_delta() {
    let (local, local_calls) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![Step::DeltaThenFail]);
    let model = routed(pair_policy(""), local, cloud);
    let mut seen = Vec::new();
    let err = model
        .stream(&req(), &mut |d: &Delta| seen.push(d.clone()))
        .await
        .unwrap_err();
    assert_eq!(err.message, "mid-stream");
    assert_eq!(seen.len(), 1);
    assert_eq!(local_calls.load(Ordering::SeqCst), 0);

    let (local, _) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, _) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Server)]);
    let model = routed(pair_policy(""), local, cloud);
    let mut seen = Vec::new();
    let reply = model
        .stream(&req(), &mut |d: &Delta| seen.push(d.clone()))
        .await
        .unwrap();
    assert_eq!(text(&reply), "local");
    assert_eq!(
        seen,
        [Delta::TextDelta {
            text: "local".into()
        }]
    );
}

#[tokio::test]
async fn budget_counts_remote_spend() {
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, cloud_calls) = scripted("cloud", vec![Step::Reply(600_000), Step::Reply(400_000)]);
    let model = routed(pair_policy(""), local, cloud);
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "local");
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 2);
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
}

/// A spend ledger that returns its scripted totals in order and, when
/// given a clock, moves it 1 ms forward on each read, so a read can
/// straddle UTC midnight. Writes are dropped.
struct ScriptedLedger {
    totals: Mutex<VecDeque<u64>>,
    clock: Option<Arc<FixedClock>>,
}

impl ScriptedLedger {
    fn new(totals: Vec<u64>, clock: Option<Arc<FixedClock>>) -> Arc<Self> {
        Arc::new(Self {
            totals: Mutex::new(totals.into()),
            clock,
        })
    }
}

#[async_trait]
impl troupekit_core::store::UsageLedger for ScriptedLedger {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        if let Some(clock) = &self.clock {
            clock.advance(1);
        }
        Ok(self
            .totals
            .lock()
            .unwrap()
            .pop_front()
            .expect("ledger script ran out"))
    }

    async fn record(&self, _: &str, _: Usage) -> Result<(), troupekit_core::error::CoreError> {
        Ok(())
    }
}

const DAY_MS: i64 = 86_400_000;

#[tokio::test]
async fn spend_read_across_midnight_uses_the_new_day() {
    let clock = Arc::new(FixedClock::new(20_000 * DAY_MS - 1));
    let ledger = ScriptedLedger::new(vec![1_000_000, 0, 0], Some(clock.clone()));
    let (local, local_calls) = scripted("local", vec![]);
    let (cloud, cloud_calls) = scripted("cloud", vec![Step::Reply(0)]);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(1, 2))
        .clock(clock)
        .ledger(ledger)
        .build()
        .unwrap();
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 1);
    assert_eq!(local_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn reply_is_billed_at_the_target_that_served() {
    let (local, _) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, _) = scripted("cloud", vec![Step::Reply(0), Step::Reply(0)]);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(1_000_000, 2_000_000))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .build()
        .unwrap();
    assert!(model.prices_replies());
    let cloud_reply = model.complete(&req()).await.unwrap();
    assert_eq!(text(&cloud_reply), "cloud");
    assert_eq!(
        cloud_reply.usage.cost_usd_micros, 30,
        "10 in at 1, 10 out at 2"
    );
    let streamed = model.stream(&req(), &mut |_: &Delta| {}).await.unwrap();
    assert_eq!(streamed.usage.cost_usd_micros, 30);
    let small = model.view(RouteTags::default().with_tier("small"));
    let local_reply = small.complete(&req()).await.unwrap();
    assert_eq!(text(&local_reply), "local");
    assert_eq!(local_reply.usage.cost_usd_micros, 0);
}

use troupekit_providers::model::FailedCall;

/// A model whose every call fails after its provider reported 10 input
/// and 10 output tokens, as a stream cut after its usage does.
struct FailsBilled(&'static str);

fn cut_after_usage() -> FailedCall {
    FailedCall {
        error: ProviderError::new(ProviderErrorKind::Server, "cut after usage"),
        usage: Usage {
            input_tokens: 10,
            output_tokens: 10,
            cost_usd_micros: 0,
            ..Default::default()
        },
    }
}

#[async_trait]
impl Model for FailsBilled {
    fn id(&self) -> &str {
        self.0
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        Err(cut_after_usage().error)
    }

    async fn stream(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        Err(cut_after_usage().error)
    }

    async fn complete_billed(
        &self,
        _: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        Err(cut_after_usage())
    }

    async fn stream_billed(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        Err(cut_after_usage())
    }
}

struct CutAfterDelta(&'static str);

#[async_trait]
impl Model for CutAfterDelta {
    fn id(&self) -> &str {
        self.0
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        unreachable!("the route asks for the billed call")
    }

    async fn stream(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        unreachable!("the route asks for the billed call")
    }

    async fn complete_billed(
        &self,
        _: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        let mut failed = cut_after_usage();
        failed.error.message = "cut whole".into();
        Err(failed)
    }

    async fn stream_billed(
        &self,
        _: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        on_delta(&Delta::ToolCallArgs {
            index: 0,
            json: "{".into(),
        });
        let mut failed = cut_after_usage();
        failed.error.message = "cut mid-stream".into();
        Err(failed)
    }
}

fn two_cuts() -> Usage {
    Usage {
        input_tokens: 20,
        output_tokens: 20,
        cost_usd_micros: 30,
        ..Default::default()
    }
}

#[tokio::test]
async fn a_routed_stream_stops_at_a_delta_and_bills_every_target() {
    let ledger = Arc::new(RecordingLedger::default());
    let cloud: Arc<dyn Model> = Arc::new(FailsBilled("cloud"));
    let local: Arc<dyn Model> = Arc::new(CutAfterDelta("local"));
    let model = billed_pair("", local, cloud, ledger.clone());
    let mut seen = 0;
    let failed = model
        .stream_billed(&req(), &mut |_: &Delta| seen += 1)
        .await
        .unwrap_err();
    assert_eq!(failed.error.message, "cut mid-stream");
    assert_eq!(failed.usage, two_cuts());
    assert_eq!((seen, ledger.costs()), (1, vec![30]));

    let ledger = Arc::new(RecordingLedger::default());
    let (local, local_calls) = scripted("local", vec![]);
    let cloud: Arc<dyn Model> = Arc::new(CutAfterDelta("cloud"));
    let model = billed_pair("", local, cloud, ledger.clone());
    let failed = model
        .stream_billed(&req(), &mut |_: &Delta| {})
        .await
        .unwrap_err();
    assert_eq!(failed.error.message, "cut mid-stream");
    assert_eq!(failed.usage.cost_usd_micros, 30);
    assert_eq!(ledger.costs(), [30]);
    assert_eq!(local_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_routed_call_that_fails_everywhere_bills_every_target() {
    for (stream, message) in [(false, "cut whole"), (true, "cut after usage")] {
        let ledger = Arc::new(RecordingLedger::default());
        let cloud: Arc<dyn Model> = Arc::new(FailsBilled("cloud"));
        let local: Arc<dyn Model> = if stream {
            Arc::new(FailsBilled("local"))
        } else {
            Arc::new(CutAfterDelta("local"))
        };
        let model = billed_pair("", local, cloud, ledger.clone());
        let failed = if stream {
            model.stream_billed(&req(), &mut |_: &Delta| {}).await
        } else {
            model.complete_billed(&req()).await
        }
        .unwrap_err();
        assert_eq!(failed.error.message, message);
        assert_eq!(failed.usage, two_cuts(), "stream {stream}");
        assert_eq!(ledger.costs(), [30], "stream {stream}");
    }
}

/// A spend ledger that keeps every write; reads return the costs so far.
#[derive(Default)]
struct RecordingLedger(Mutex<Vec<Usage>>);

impl RecordingLedger {
    fn costs(&self) -> Vec<u64> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|u| u.cost_usd_micros)
            .collect()
    }
}

#[async_trait]
impl troupekit_core::store::UsageLedger for RecordingLedger {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(self.costs().iter().sum())
    }

    async fn record(&self, _: &str, usage: Usage) -> Result<(), troupekit_core::error::CoreError> {
        self.0.lock().unwrap().push(usage);
        Ok(())
    }
}

fn billed_pair(
    extra: &str,
    local: Arc<dyn Model>,
    cloud: Arc<dyn Model>,
    ledger: Arc<RecordingLedger>,
) -> RoutedModel {
    RoutedModel::builder(pair_policy(extra))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(1_000_000, 2_000_000))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger)
        .build()
        .unwrap()
}

#[tokio::test]
async fn a_failed_remote_call_that_reported_usage_is_charged_once() {
    for stream in [false, true] {
        let ledger = Arc::new(RecordingLedger::default());
        let (local, local_calls) = scripted("local", vec![]);
        let cloud: Arc<dyn Model> = Arc::new(FailsBilled("cloud"));
        let model = billed_pair(
            "[fallback]\non_error = false\n",
            local,
            cloud,
            ledger.clone(),
        );
        let failed = if stream {
            model.stream_billed(&req(), &mut |_: &Delta| {}).await
        } else {
            model.complete_billed(&req()).await
        }
        .unwrap_err();
        assert_eq!(failed.error.message, "cut after usage");
        assert_eq!(failed.usage.cost_usd_micros, 30, "10 in at 1, 10 out at 2");
        assert_eq!(ledger.costs(), [30], "stream {stream}");
        assert_eq!(local_calls.load(Ordering::SeqCst), 0);
    }
}

#[tokio::test]
async fn a_failed_remote_call_before_a_fallback_is_charged_and_billed() {
    let ledger = Arc::new(RecordingLedger::default());
    let (local, _) = scripted("local", vec![Step::Reply(0)]);
    let cloud: Arc<dyn Model> = Arc::new(FailsBilled("cloud"));
    let model = billed_pair("", local, cloud, ledger.clone());
    let reply = model.complete(&req()).await.unwrap();
    assert_eq!(text(&reply), "local");
    assert_eq!(
        reply.usage,
        Usage {
            input_tokens: 10,
            output_tokens: 10,
            cost_usd_micros: 0,
            ..Default::default()
        },
        "a plain call returns the local reply's own usage"
    );
    assert_eq!(ledger.costs(), [30], "the failed cloud try is charged");
    let ledger = Arc::new(RecordingLedger::default());
    let (local, _) = scripted("local", vec![Step::Reply(0)]);
    let cloud: Arc<dyn Model> = Arc::new(FailsBilled("cloud"));
    let model = billed_pair("", local, cloud, ledger.clone());
    let billed = model.complete_billed(&req()).await.unwrap();
    assert_eq!(
        billed.usage,
        Usage {
            input_tokens: 20,
            output_tokens: 20,
            cost_usd_micros: 30,
            ..Default::default()
        },
        "the billed reply carries the failed cloud try too"
    );
    assert_eq!(ledger.costs(), [30], "only the remote try is charged");
}

#[tokio::test]
async fn a_failed_remote_call_is_charged_its_bound_and_every_allowed_search() {
    use troupekit_core::tool::{HostedTool, ToolSpec};
    let ledger = Arc::new(RecordingLedger::default());
    let (local, _) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Server)]);
    let searched = Price {
        search_usd_micros: 10_000,
        ..price(1_000_000, 2_000_000)
    };
    let model = RoutedModel::builder(pair_policy("[fallback]\non_error = false\n"))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, searched)
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap();
    let mut r = req();
    r.tools.push(ToolSpec {
        name: "web_search".into(),
        description: String::new(),
        schema: serde_json::json!({}),
        hosted: Some(HostedTool::WebSearch { max_uses: 2 }),
    });
    let failed = model.complete_billed(&r).await.unwrap_err();
    let tokens = Usage {
        input_tokens: r.max_input_tokens(),
        output_tokens: u64::from(r.max_tokens),
        cost_usd_micros: 0,
        ..Default::default()
    };
    let want = searched.cost_usd_micros(&tokens) + 2 * 10_000;
    assert_eq!(
        (failed.usage.input_tokens, failed.usage.output_tokens),
        (tokens.input_tokens, tokens.output_tokens),
        "a failed call of a model that reports no usage was billed nothing"
    );
    assert_eq!(
        failed.usage.cost_usd_micros, want,
        "the search fees were dropped"
    );
    assert_eq!(ledger.costs(), [want]);
}

#[tokio::test]
async fn failed_calls_without_usage_or_on_device_charge_nothing() {
    let ledger = Arc::new(RecordingLedger::default());
    let (local, _) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Auth)]);
    let model = billed_pair(
        "[fallback]\non_error = false\n",
        local,
        cloud,
        ledger.clone(),
    );
    let failed = model.complete_billed(&req()).await.unwrap_err();
    assert_eq!(failed.usage, Usage::default());
    let local: Arc<dyn Model> = Arc::new(FailsBilled("local"));
    let (cloud, cloud_calls) = scripted("cloud", vec![]);
    let private =
        billed_pair("", local, cloud, ledger.clone()).view(RouteTags::default().with_private(true));
    let failed = private.complete_billed(&req()).await.unwrap_err();
    assert_eq!(failed.usage.cost_usd_micros, 0, "the device is free");
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 0);
    assert!(ledger.costs().is_empty(), "{:?}", ledger.costs());
}

/// A spend ledger whose first write fails; later writes add up. Reads
/// return what was written.
#[derive(Default)]
struct FlakyLedger {
    writes: AtomicUsize,
    total: Mutex<u64>,
}

#[async_trait]
impl troupekit_core::store::UsageLedger for FlakyLedger {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(*self.total.lock().unwrap())
    }

    async fn record(&self, _: &str, usage: Usage) -> Result<(), troupekit_core::error::CoreError> {
        if self.writes.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(troupekit_core::error::CoreError::Store("disk full".into()));
        }
        *self.total.lock().unwrap() += usage.cost_usd_micros;
        Ok(())
    }
}

#[tokio::test]
async fn failed_spend_write_still_counts_and_is_retried() {
    let ledger = Arc::new(FlakyLedger::default());
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, cloud_calls) = scripted("cloud", vec![Step::Reply(600_000), Step::Reply(600_000)]);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, Price::FREE)
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = tracer_into(&sink);
    assert_eq!(
        text(&tracer.in_scope(model.complete(&req())).await.unwrap()),
        "cloud"
    );
    drop(tracer);
    let law = traced_records(&sink)
        .into_iter()
        .find(|r| r["name"] == "law.check" && r["fields"]["law"] == "route_spend_recorded")
        .expect("the failed write is traced");
    assert_eq!(law["fields"]["held"], false);
    assert_eq!(law["fields"]["reason"], "store");
    assert_eq!(law["level"], "error");
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(
        *ledger.total.lock().unwrap(),
        1_200_000,
        "the retry wrote both"
    );
    assert_eq!(
        text(&model.complete(&req()).await.unwrap()),
        "local",
        "cap reached"
    );
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 2);
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn parked_spend_is_written_by_the_next_read() {
    let ledger = Arc::new(FlakyLedger::default());
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, _) = scripted("cloud", vec![Step::Reply(1_000_000)]);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, Price::FREE)
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap();
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(*ledger.total.lock().unwrap(), 0, "the first write failed");
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "local");
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *ledger.total.lock().unwrap(),
        1_000_000,
        "the cap read wrote the parked spend"
    );
}

/// A ledger that holds every call and fails every `record_held` while
/// `down`. Counts the writes tried and keeps the hold id and cost of each
/// write that landed.
#[derive(Default)]
struct UnwritingLedger {
    down: std::sync::atomic::AtomicBool,
    holds: AtomicUsize,
    tries: AtomicUsize,
    written: Mutex<Vec<(u64, u64)>>,
}

#[async_trait]
impl troupekit_core::store::UsageLedger for UnwritingLedger {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(self.written.lock().unwrap().iter().map(|w| w.1).sum())
    }

    async fn record(&self, _: &str, _: Usage) -> Result<(), troupekit_core::error::CoreError> {
        unreachable!("held spend is written with record_held")
    }

    async fn hold(
        &self,
        _: &[(&str, u64)],
        _: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        let id = self.holds.fetch_add(1, Ordering::SeqCst) as u64 + 1;
        Ok(troupekit_core::store::Hold::Held(id))
    }

    async fn record_held(
        &self,
        _: &str,
        usage: Usage,
        hold: u64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.tries.fetch_add(1, Ordering::SeqCst);
        if self.down.load(Ordering::SeqCst) {
            return Err(troupekit_core::error::CoreError::Store("disk full".into()));
        }
        let mut written = self.written.lock().unwrap();
        written.push((hold, usage.cost_usd_micros));
        Ok(())
    }
}

#[tokio::test]
async fn a_pass_of_failed_writes_is_one_record_and_each_charge_is_written_once() {
    let ledger = Arc::new(UnwritingLedger::default());
    ledger.down.store(true, Ordering::SeqCst);
    let costs: Vec<u64> = (1..=20).map(|n| 39_500 + n * 1_000).collect();
    let steps = costs.iter().map(|c| Step::Reply(*c)).collect();
    let (cloud, _) = scripted("cloud", steps);
    let (local, _) = scripted(
        "local",
        vec![Step::Reply(0), Step::Reply(0), Step::Reply(0)],
    );
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(1, 2))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap();
    for _ in &costs {
        assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    }
    let sum: u64 = costs.iter().sum();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = tracer_into(&sink);
    let tried = ledger.tries.load(Ordering::SeqCst);
    let reply = tracer.in_scope(model.complete(&req())).await.unwrap();
    assert_eq!(text(&reply), "local", "the parked spend reaches the cap");
    drop(tracer);
    assert_eq!(ledger.tries.load(Ordering::SeqCst) - tried, 20, "one pass");
    let laws: Vec<_> = traced_records(&sink)
        .into_iter()
        .filter(|r| r["name"] == "law.check" && r["fields"]["law"] == "route_spend_recorded")
        .collect();
    assert_eq!(laws.len(), 1, "one record for the pass");
    assert_eq!(laws[0]["level"], "error");
    assert_eq!(laws[0]["fields"]["held"], false);
    assert_eq!(laws[0]["fields"]["failed"], 20);
    assert_eq!(laws[0]["fields"]["owed_usd_micros"], sum);
    assert_eq!(laws[0]["fields"]["reason"], "store");
    ledger.down.store(false, Ordering::SeqCst);
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "local");
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "local");
    let mut written = ledger.written.lock().unwrap().clone();
    written.sort_unstable();
    let expected: Vec<(u64, u64)> = (1..).zip(costs).collect();
    assert_eq!(written, expected, "each charge is written once");
}

/// A remote model that signals when a call starts and answers only once
/// released, so a test can hold one call in flight.
#[derive(Default)]
struct Gated {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    calls: AtomicUsize,
    extra: u32,
}

#[async_trait]
impl Model for Gated {
    fn id(&self) -> &str {
        "cloud"
    }

    fn extra_calls(&self, _: &CompletionRequest) -> u32 {
        self.extra
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        self.release.notified().await;
        Ok(answer("cloud", 0))
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

#[tokio::test]
async fn in_flight_remote_call_holds_the_cap() {
    let gate = Arc::new(Gated::default());
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let costly = price(0, 100_000_000_000);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", gate.clone(), costly)
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .build()
        .unwrap();
    let request = req();
    let first = model.complete(&request);
    let second = async {
        gate.entered.notified().await;
        let wait = std::time::Duration::from_secs(5);
        let reply = tokio::time::timeout(wait, model.complete(&req())).await;
        gate.release.notify_one();
        reply
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(text(&first.unwrap()), "cloud");
    let second = second.expect("the second call never waited on the cloud");
    assert_eq!(
        text(&second.unwrap()),
        "local",
        "the reservation held the cap"
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
}

/// A ledger that keeps holds, as one shared by several processes does:
/// a hold fits when the total plus the live holds plus the amount stays
/// within the cap. Its first `refusals` records fail with a store error.
#[derive(Default)]
struct HoldingLedger {
    total: Mutex<u64>,
    holds: Mutex<std::collections::BTreeMap<u64, u64>>,
    next: AtomicUsize,
    records: AtomicUsize,
    gate: Option<Arc<Gated>>,
    refusals: AtomicUsize,
}

/// Takes one refusal from `left` when any remain, with a compare-exchange
/// loop that runs on every toolchain from the 1.85 MSRV on. Input: the
/// count. Output: true when a refusal was taken, so the record fails.
fn take_refusal(left: &AtomicUsize) -> bool {
    let mut n = left.load(Ordering::SeqCst);
    loop {
        if n == 0 {
            return false;
        }
        match left.compare_exchange(n, n - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return true,
            Err(seen) => n = seen,
        }
    }
}

#[async_trait]
impl troupekit_core::store::UsageLedger for HoldingLedger {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(*self.total.lock().unwrap())
    }

    async fn record(&self, _: &str, usage: Usage) -> Result<(), troupekit_core::error::CoreError> {
        let refused = take_refusal(&self.refusals);
        if refused {
            return Err(troupekit_core::error::CoreError::Store(
                "ledger down".into(),
            ));
        }
        *self.total.lock().unwrap() += usage.cost_usd_micros;
        let first = self.records.fetch_add(1, Ordering::SeqCst) == 0;
        if let (true, Some(gate)) = (first, &self.gate) {
            gate.entered.notify_one();
            gate.release.notified().await;
        }
        Ok(())
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        let mut holds = self.holds.lock().unwrap();
        let used = *self.total.lock().unwrap() + holds.values().sum::<u64>();
        if let Some(at) = caps.iter().position(|(_, max)| used + amount > *max) {
            return Ok(troupekit_core::store::Hold::Crossed(at));
        }
        let id = self.next.fetch_add(1, Ordering::SeqCst) as u64;
        holds.insert(id, amount);
        Ok(troupekit_core::store::Hold::Held(id))
    }

    async fn held(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(self.holds.lock().unwrap().values().sum())
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        self.holds.lock().unwrap().remove(&id);
        Ok(())
    }
}

#[tokio::test]
async fn an_in_flight_call_in_one_process_holds_the_cap_for_another() {
    let ledger = Arc::new(HoldingLedger::default());
    let gate = Arc::new(Gated::default());
    let costly = price(0, 100_000_000_000);
    let host = |cloud: Arc<dyn Model>, local: Arc<dyn Model>| {
        RoutedModel::builder(pair_policy(""))
            .on_device("local", local, Price::FREE)
            .remote("cloud", cloud, costly)
            .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
            .ledger(ledger.clone())
            .build()
            .unwrap()
    };
    let (local_a, _) = scripted("local", vec![]);
    let (local_b, local_b_calls) = scripted("local", vec![Step::Reply(0)]);
    let (cloud_b, cloud_b_calls) = scripted("cloud", vec![Step::Reply(0)]);
    let a = host(gate.clone(), local_a);
    let b = host(cloud_b, local_b);
    let request = req();
    let first = a.complete(&request);
    let second = async {
        gate.entered.notified().await;
        assert!(
            *ledger.holds.lock().unwrap().values().next().unwrap() > 0,
            "the in-flight call holds in the ledger"
        );
        let reply = b.complete(&req()).await;
        gate.release.notify_one();
        reply
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(text(&first.unwrap()), "cloud");
    assert_eq!(
        text(&second.unwrap()),
        "local",
        "the other process sees the hold"
    );
    assert_eq!(cloud_b_calls.load(Ordering::SeqCst), 0);
    assert_eq!(local_b_calls.load(Ordering::SeqCst), 1);
    assert!(
        ledger.holds.lock().unwrap().is_empty(),
        "a charged call releases its hold"
    );
}

/// A remote model whose call number `waits`, counted from 0, signals and
/// answers only once released; every other call answers at once. Each
/// answer costs `cost`.
struct Ordered {
    waits: usize,
    cost: u64,
    calls: AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Ordered {
    fn new(waits: usize, cost: u64) -> Arc<Ordered> {
        Arc::new(Ordered {
            waits,
            cost,
            calls: AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        })
    }
}

#[async_trait]
impl Model for Ordered {
    fn id(&self) -> &str {
        "cloud"
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == self.waits {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(answer("cloud", self.cost))
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

fn held_by(ledger: &Arc<HoldingLedger>, cloud: Arc<dyn Model>) -> RoutedModel {
    let (local, _) = scripted("local", vec![]);
    RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(0, 1_000_000_000))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap()
}

/// A charge's ledger hold is released once its own spend is written, even
/// when another call parked spend under the same day key while the write
/// ran.
#[tokio::test]
async fn a_charge_releases_its_hold_when_other_spend_is_still_parked() {
    let gate = Arc::new(Gated::default());
    let ledger = Arc::new(HoldingLedger {
        gate: Some(gate.clone()),
        ..HoldingLedger::default()
    });
    let cloud = Ordered::new(0, 5_000);
    let model = held_by(&ledger, cloud.clone());
    let request = req();
    let b = model.complete(&request);
    let a = async {
        cloud.entered.notified().await;
        model.complete(&req()).await
    };
    let steer = async {
        gate.entered.notified().await;
        cloud.release.notify_one();
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        gate.release.notify_one();
    };
    let (b, a, ()) = tokio::join!(b, a, steer);
    assert_eq!(text(&a.unwrap()), "cloud");
    assert_eq!(text(&b.unwrap()), "cloud");
    assert_eq!(cloud.calls.load(Ordering::SeqCst), 2);
    assert!(
        ledger.holds.lock().unwrap().is_empty(),
        "each charge released its own hold: {:?}",
        ledger.holds.lock().unwrap()
    );
}

/// A charge whose own write is refused keeps its ledger hold; the next
/// write that lands its spend releases it.
#[tokio::test]
async fn a_refused_charge_keeps_its_hold_until_its_spend_is_written() {
    let ledger = Arc::new(HoldingLedger {
        refusals: AtomicUsize::new(1),
        ..HoldingLedger::default()
    });
    let cloud = Ordered::new(usize::MAX, 5_000);
    let model = held_by(&ledger, cloud.clone());
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(
        ledger.holds.lock().unwrap().len(),
        1,
        "the refused spend keeps its hold"
    );
    assert_eq!(*ledger.total.lock().unwrap(), 0);
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert!(
        ledger.holds.lock().unwrap().is_empty(),
        "the later write landed both spends"
    );
    assert!(*ledger.total.lock().unwrap() > 0);
}

/// A flush that holds nothing of its own, here the next call's admission
/// read, writes a refused charge's spend and releases that charge's hold
/// before the next call is answered.
#[tokio::test]
async fn a_flush_that_lands_a_refused_charge_releases_its_hold() {
    let ledger = Arc::new(HoldingLedger {
        refusals: AtomicUsize::new(1),
        ..HoldingLedger::default()
    });
    let cloud = Ordered::new(1, 5_000);
    let model = held_by(&ledger, cloud.clone());
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    let first: Vec<u64> = ledger.holds.lock().unwrap().keys().copied().collect();
    assert_eq!(first.len(), 1);
    let request = req();
    let next = model.complete(&request);
    let check = async {
        cloud.entered.notified().await;
        let live: Vec<u64> = ledger.holds.lock().unwrap().keys().copied().collect();
        assert!(
            *ledger.total.lock().unwrap() > 0,
            "the admission flush wrote the parked spend"
        );
        assert!(
            !live.contains(&first[0]),
            "the flush released the first hold: {live:?}"
        );
        assert_eq!(live.len(), 1, "only the call in flight holds");
        cloud.release.notify_one();
    };
    let (reply, ()) = tokio::join!(next, check);
    assert_eq!(text(&reply.unwrap()), "cloud");
    assert!(ledger.holds.lock().unwrap().is_empty());
}

/// Each target's bound, 16 output tokens, costs 600_000 of the 1_000_000
/// daily cap. The failed cloud call is billed its bound, so the spare
/// fits only once the cloud's hold is freed: with that hold kept, spend,
/// hold and the spare's bound cross the cap and the spare is refused.
#[tokio::test]
async fn a_failed_remote_call_frees_its_ledger_hold_for_the_fallback() {
    let policy = RoutePolicy::parse(
        "office.toml",
        "name = \"office\"\ndefault = \"cloud\"\norder = [\"cloud\", \"spare\"]\n\
         [[target]]\nid = \"cloud\"\ntiers = [\"large\"]\n\
         [[target]]\nid = \"spare\"\ntiers = [\"large\"]\n\
         [budget]\ncloud_usd_per_day = 1.0\n",
    )
    .unwrap();
    for stream in [false, true] {
        let ledger = Arc::new(HoldingLedger::default());
        let (cloud, cloud_calls) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Server)]);
        let (spare, spare_calls) = scripted("spare", vec![Step::Reply(0)]);
        let bound_600k = price(0, 37_500_000_000);
        let model = RoutedModel::builder(policy.clone())
            .remote("cloud", cloud, bound_600k)
            .remote("spare", spare, bound_600k)
            .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
            .ledger(ledger.clone())
            .build()
            .unwrap();
        let reply = if stream {
            model.stream(&req(), &mut |_: &Delta| {}).await
        } else {
            model.complete(&req()).await
        };
        assert_eq!(text(&reply.unwrap()), "spare");
        assert_eq!(cloud_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            spare_calls.load(Ordering::SeqCst),
            1,
            "the failed call's hold was gone"
        );
        assert!(ledger.holds.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_cancelled_charge_records_its_spend_once() {
    let gate = Arc::new(Gated::default());
    let ledger = Arc::new(HoldingLedger {
        gate: Some(gate.clone()),
        ..HoldingLedger::default()
    });
    let (local, _) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![Step::Reply(0), Step::Reply(0)]);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(1_000_000, 2_000_000))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap();
    let request = req();
    tokio::select! {
        _ = model.complete(&request) => panic!("the first record is gated"),
        _ = gate.entered.notified() => {}
    }
    gate.release.notify_one();
    let second = model.complete(&req()).await.unwrap();
    assert_eq!(text(&second), "cloud");
    for _ in 0..100 {
        if ledger.records.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        *ledger.total.lock().unwrap(),
        60,
        "each reply costs 30 and is recorded once"
    );
}

#[tokio::test]
async fn an_in_flight_call_reserves_its_extra_calls_against_the_cap() {
    let gate = Arc::new(Gated {
        extra: 1,
        ..Gated::default()
    });
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let one_call_is_most_of_the_cap = price(0, 37_500_000_000);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", gate.clone(), one_call_is_most_of_the_cap)
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .build()
        .unwrap();
    let request = req();
    let first = model.complete(&request);
    let second = async {
        gate.entered.notified().await;
        let wait = std::time::Duration::from_secs(5);
        let reply = tokio::time::timeout(wait, model.complete(&req())).await;
        gate.release.notify_one();
        reply
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(text(&first.unwrap()), "cloud");
    let second = second.expect("the second call went to the cloud: one call was reserved, not two");
    assert_eq!(text(&second.unwrap()), "local");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_in_flight_search_call_holds_the_cap_for_its_search_fees() {
    use troupekit_core::tool::{HostedTool, ToolSpec};
    let hosted = HostedTool::WebSearch { max_uses: 1 };
    let search = || {
        let mut search = req();
        search.tools = vec![ToolSpec {
            name: hosted.name().into(),
            description: "d".into(),
            schema: serde_json::json!({"type": "object"}),
            hosted: Some(hosted),
        }];
        search
    };
    let gate = Arc::new(Gated::default());
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let fees_only = Price {
        search_usd_micros: 1_000_000,
        ..price(0, 0)
    };
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", gate.clone(), fees_only)
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .build()
        .unwrap();
    let request = search();
    let first = model.complete(&request);
    let second = async {
        gate.entered.notified().await;
        let wait = std::time::Duration::from_secs(5);
        let reply = tokio::time::timeout(wait, model.complete(&search())).await;
        gate.release.notify_one();
        reply
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(text(&first.unwrap()), "cloud");
    let second = second.expect("the second call passed the cap and waited on the cloud");
    assert_eq!(
        text(&second.unwrap()),
        "local",
        "the reservation left out the search fees"
    );
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_in_flight_call_holds_the_search_fees_of_its_extra_calls() {
    use troupekit_core::tool::{HostedTool, ToolSpec};
    let hosted = HostedTool::WebSearch { max_uses: 1 };
    let search = || {
        let mut search = req();
        search.tools = vec![ToolSpec {
            name: hosted.name().into(),
            description: "d".into(),
            schema: serde_json::json!({"type": "object"}),
            hosted: Some(hosted),
        }];
        search
    };
    let gate = Arc::new(Gated {
        extra: 1,
        ..Gated::default()
    });
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let one_fee_is_most_of_the_cap = Price {
        search_usd_micros: 600_000,
        ..price(0, 0)
    };
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", gate.clone(), one_fee_is_most_of_the_cap)
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .build()
        .unwrap();
    let request = search();
    let first = model.complete(&request);
    let second = async {
        gate.entered.notified().await;
        let wait = std::time::Duration::from_secs(5);
        let reply = tokio::time::timeout(wait, model.complete(&search())).await;
        gate.release.notify_one();
        reply
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(text(&first.unwrap()), "cloud");
    let second =
        second.expect("the second call went to the cloud: one call's fees were reserved, not two");
    assert_eq!(text(&second.unwrap()), "local");
    assert_eq!(gate.calls.load(Ordering::SeqCst), 1);
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_routed_view_reports_the_extra_calls_of_the_targets_it_reaches() {
    let gate: Arc<dyn Model> = Arc::new(Gated {
        extra: 1,
        ..Gated::default()
    });
    let (local, _) = scripted("local", vec![]);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", Arc::new(ZeroFailures(local)), Price::FREE)
        .remote("cloud", gate, price(1, 2))
        .build()
        .unwrap();
    assert_eq!(
        model.extra_calls(&req()),
        2,
        "the cloud target's two calls and the free local target's reply"
    );
    let extra: Vec<(String, u32)> = model
        .views("r")
        .into_iter()
        .map(|(name, view, _)| (name, view.extra_calls(&req())))
        .collect();
    assert_eq!(
        extra,
        [
            ("r".to_owned(), 2),
            ("r:private".to_owned(), 0),
            ("r:small".to_owned(), 0),
            ("r:large".to_owned(), 1),
        ]
    );
}

#[test]
fn a_metered_route_reserves_a_try_for_a_free_http_target() {
    let (free, _) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![]);
    let model = RoutedModel::builder(pair_policy(""))
        .remote("local", free, Price::FREE)
        .remote("cloud", cloud, price(1, 2))
        .build()
        .unwrap();
    assert_eq!(
        model.extra_calls(&req()),
        1,
        "a free target's failure can carry billable usage, so its try is reserved"
    );
}

struct ZeroFailures(Arc<dyn Model>);

#[async_trait]
impl Model for ZeroFailures {
    fn id(&self) -> &str {
        self.0.id()
    }

    fn failures_carry_usage(&self) -> bool {
        false
    }

    async fn complete(&self, req: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.0.complete(req).await
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        on_delta: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.0.stream(req, on_delta).await
    }
}

#[test]
fn a_route_reserves_the_free_local_target_a_cloud_failure_can_move_the_call_to() {
    let (local, _) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![]);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", Arc::new(ZeroFailures(local)), Price::FREE)
        .remote("cloud", cloud, price(1, 2))
        .build()
        .unwrap();
    assert!(model.failures_carry_usage(), "the cloud target's can");
    assert_eq!(
        model.extra_calls(&req()),
        1,
        "a cloud failure's spend joins the local reply's usage, which a parent prices, so the local try is reserved"
    );
}

#[tokio::test]
async fn a_routed_call_that_falls_back_reports_every_target_it_bills() {
    let two_clouds = |extra: &str| {
        let policy = RoutePolicy::parse(
            "two.toml",
            &format!("name = \"two\"\n[[target]]\nid = \"a\"\n[[target]]\nid = \"b\"\n{extra}"),
        )
        .unwrap();
        let (a, _) = scripted("a", vec![Step::Fail(ProviderErrorKind::Server)]);
        let (b, _) = scripted("b", vec![Step::Fail(ProviderErrorKind::Server)]);
        RoutedModel::builder(policy)
            .remote("a", a, price(1, 2))
            .remote("b", b, price(1, 2))
            .build()
            .unwrap()
    };
    let model = two_clouds("");
    let request = req();
    let failed = model.complete_billed(&request).await.unwrap_err();
    let extra = model.extra_calls(&request);
    assert_eq!(extra, 1, "a fallback to the second cloud is one more call");
    let bound = u64::from(request.max_tokens);
    assert_eq!(failed.usage.output_tokens, 2 * bound);
    assert!(
        failed.usage.output_tokens <= u64::from(extra + 1) * bound,
        "the route billed more calls than it reported"
    );
    let stops = two_clouds("[fallback]\non_error = false\n");
    assert_eq!(stops.extra_calls(&request), 0, "no fallback, one call");
}

const LOCAL_FIRST: &str = r#"
name = "office"
default = "local"
order = ["local", "cloud"]
[[target]]
id = "local"
[[target]]
id = "cloud"
[budget]
cloud_usd_per_day = 1.0
"#;

#[tokio::test]
async fn remote_fallback_rechecks_the_cap() {
    let ledger = ScriptedLedger::new(vec![0, 1_000_000, 0, 1_000_000], None);
    let (local, local_calls) = scripted(
        "local",
        vec![
            Step::Fail(ProviderErrorKind::Server),
            Step::Fail(ProviderErrorKind::Server),
        ],
    );
    let (cloud, cloud_calls) = scripted("cloud", vec![]);
    let model = RoutedModel::builder(RoutePolicy::parse("office.toml", LOCAL_FIRST).unwrap())
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(1, 2))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger)
        .build()
        .unwrap();
    let err = model.complete(&req()).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Server);
    let err = model.stream(&req(), &mut |_: &Delta| {}).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Server);
    assert_eq!(local_calls.load(Ordering::SeqCst), 2);
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 0, "the cap was reached");
}

#[tokio::test]
async fn last_failure_emits_no_fallback() {
    let mut spans = Vec::new();
    for stream in [false, true] {
        let (local, _) = scripted("local", vec![Step::Fail(ProviderErrorKind::Server)]);
        let (cloud, _) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Server)]);
        let model = routed(pair_policy(""), local, cloud);
        let sink = Arc::new(troupekit_trace::MemorySink::default());
        let tracer = tracer_into(&sink);
        let failed = if stream {
            let mut ignore = |_: &Delta| {};
            tracer.in_scope(model.stream(&req(), &mut ignore)).await
        } else {
            tracer.in_scope(model.complete(&req())).await
        };
        assert!(failed.is_err());
        drop(tracer);
        let records = traced_records(&sink);
        let fallbacks: Vec<_> = records
            .iter()
            .filter(|r| r["t"] == "event" && r["name"] == "route.fallback")
            .collect();
        assert_eq!(fallbacks.len(), 1, "only the attempt that followed");
        assert_eq!(fallbacks[0]["fields"]["from"], "cloud");
        let decided: Vec<_> = records
            .iter()
            .filter(|r| r["name"] == "route.decide")
            .map(|r| r["fields"].clone())
            .collect();
        assert!(!decided.is_empty(), "the route opens its span");
        spans.push(decided);
    }
    assert_eq!(spans[0], spans[1], "a stream records the same span fields");
}

#[tokio::test]
async fn uncapped_route_omits_spend_field() {
    let end_fields = |policy: RoutePolicy| async move {
        let (local, _) = scripted("local", vec![Step::Reply(0)]);
        let (cloud, _) = scripted("cloud", vec![]);
        let model = routed(policy, local, cloud).view(RouteTags::default().with_tier("small"));
        let sink = Arc::new(troupekit_trace::MemorySink::default());
        let tracer = tracer_into(&sink);
        tracer.in_scope(model.complete(&req())).await.unwrap();
        drop(tracer);
        traced_records(&sink)
            .into_iter()
            .find(|r| r["t"] == "end" && r["fields"]["plan"].is_string())
            .expect("the route.decide span ends")["fields"]
            .clone()
    };
    let uncapped = RoutePolicy::parse(
        "office.toml",
        "name = \"office\"\n[[target]]\nid = \"local\"\ntiers = [\"small\"]\n[[target]]\nid = \"cloud\"\n",
    )
    .unwrap();
    let fields = end_fields(uncapped).await;
    assert!(fields.get("spent_today_usd_micros").is_none(), "{fields}");
    let fields = end_fields(pair_policy("")).await;
    assert_eq!(fields["spent_today_usd_micros"], 0);
}

#[test]
fn views_cover_private_and_tiers() {
    let (local, _) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![]);
    let model = routed(pair_policy(""), local, cloud);
    let views = model.views("route/office");
    let names: Vec<&str> = views.iter().map(|(n, _, _)| n.as_str()).collect();
    assert_eq!(
        names,
        [
            "route/office",
            "route/office:private",
            "route/office:small",
            "route/office:large"
        ]
    );
    for (name, view, _) in &views {
        assert_eq!(view.id(), name.as_str());
    }
    assert_eq!(views[0].2, price(1, 2));
    assert_eq!(views[1].2, Price::FREE);
    assert_eq!(views[2].2, Price::FREE);
    assert_eq!(views[3].2, price(1, 2));
    assert_eq!(model.price(), price(1, 2));
    let private_large = model.view(RouteTags::default().with_private(true).with_tier("large"));
    assert_eq!(private_large.price(), Price::FREE);
}

#[test]
fn unbound_target_is_a_build_error() {
    let (local, _) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![]);
    let err = RoutedModel::builder(pair_policy(""))
        .on_device("local", local.clone(), Price::FREE)
        .build()
        .err()
        .unwrap();
    assert!(matches!(err, RouteError::Bind { ref target, .. } if target == "cloud"));
    let err = RoutedModel::builder(pair_policy(""))
        .on_device("local", local.clone(), Price::FREE)
        .remote("cloud", cloud.clone(), Price::FREE)
        .remote("ghost", cloud.clone(), Price::FREE)
        .build()
        .err()
        .unwrap();
    assert!(matches!(err, RouteError::Bind { ref target, .. } if target == "ghost"));
    let err = RoutedModel::builder(pair_policy(""))
        .on_device("local", local.clone(), Price::FREE)
        .remote("local", cloud.clone(), Price::FREE)
        .remote("cloud", cloud, Price::FREE)
        .build()
        .err()
        .unwrap();
    assert!(matches!(err, RouteError::Bind { ref target, .. } if target == "local"));
}

use crate::common::{golden_text, scripted_model};
use troupekit_providers::transport::{Scripted as Http, ScriptedTransport};
use troupekit_providers::wire::Protocol;

fn http_pair(
    local_replies: usize,
    cloud: Vec<Http>,
) -> (
    RoutedModel,
    Arc<ScriptedTransport>,
    Arc<ScriptedTransport>,
    Arc<FixedClock>,
    NetworkState,
) {
    let ok = || Http::body(200, golden_text("openai_reply.json"));
    let (local, local_wire) =
        scripted_model(Protocol::OpenAi, (0..local_replies).map(|_| ok()).collect());
    let (cloud, cloud_wire) = scripted_model(Protocol::OpenAi, cloud);
    let clock = Arc::new(FixedClock::new(1_800_000_000_000));
    let state = NetworkState::new();
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", Arc::new(local), Price::FREE)
        .remote("cloud", Arc::new(cloud), price(1, 2))
        .network(Arc::new(state.clone()))
        .clock(clock.clone())
        .build()
        .unwrap();
    (model, local_wire, cloud_wire, clock, state)
}

#[tokio::test]
async fn private_never_routes_remote() {
    let ok = Http::body(200, golden_text("openai_reply.json"));
    let (model, local_wire, cloud_wire, _, state) = http_pair(1, vec![ok]);
    state.set(Some(true));
    let private = model.view(RouteTags::default().with_private(true));
    private.complete(&req()).await.unwrap();
    assert_eq!(local_wire.sent().len(), 1);
    assert!(cloud_wire.sent().is_empty());
}

#[tokio::test]
async fn offline_state_uses_local_transport_only() {
    let ok = Http::body(200, golden_text("openai_reply.json"));
    let (model, local_wire, cloud_wire, _, state) = http_pair(1, vec![ok]);
    state.set(Some(false));
    model.complete(&req()).await.unwrap();
    assert_eq!(local_wire.sent().len(), 1);
    assert!(cloud_wire.sent().is_empty());
}

#[tokio::test]
async fn remote_failure_falls_back_to_local() {
    let (model, local_wire, cloud_wire, _, _) =
        http_pair(1, vec![Http::body(503, "upstream down")]);
    model.complete(&req()).await.unwrap();
    assert_eq!(cloud_wire.sent().len(), 1);
    assert_eq!(local_wire.sent().len(), 1);
}

#[tokio::test]
async fn network_errors_flip_passive_probe_offline() {
    let (model, local_wire, cloud_wire, clock, _) = http_pair(3, vec![]);
    model.complete(&req()).await.unwrap();
    assert_eq!(cloud_wire.sent().len(), 1);
    assert_eq!(local_wire.sent().len(), 1);
    model.complete(&req()).await.unwrap();
    assert_eq!(cloud_wire.sent().len(), 1);
    assert_eq!(local_wire.sent().len(), 2);
    clock.advance(30_000);
    model.complete(&req()).await.unwrap();
    assert_eq!(cloud_wire.sent().len(), 2);
    assert_eq!(local_wire.sent().len(), 3);
}

fn traced_records(sink: &troupekit_trace::MemorySink) -> Vec<serde_json::Value> {
    sink.lines()
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn tracer_into(sink: &Arc<troupekit_trace::MemorySink>) -> troupekit_trace::Tracer {
    troupekit_trace::Tracer::builder()
        .sink(sink.clone())
        .build()
        .unwrap()
}

#[tokio::test]
async fn route_decide_emits_routing_span() {
    let (local, _) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, _) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Server)]);
    let model = routed(pair_policy(""), local, cloud);
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = tracer_into(&sink);
    tracer.in_scope(model.complete(&req())).await.unwrap();
    drop(tracer);
    let records = traced_records(&sink);
    let start = records
        .iter()
        .find(|r| r["t"] == "start" && r["name"] == "route.decide")
        .expect("a route.decide span");
    assert_eq!(start["cat"], "routing");
    assert_eq!(start["fields"]["private"], false);
    let end = records
        .iter()
        .find(|r| r["t"] == "end" && r["span"] == start["span"])
        .expect("the span ends");
    assert_eq!(end["ok"], true);
    assert_eq!(end["fields"]["plan"], "cloud,local");
    assert_eq!(end["fields"]["chosen"], "local");
    let fallback = records
        .iter()
        .find(|r| r["t"] == "event" && r["name"] == "route.fallback")
        .expect("a route.fallback event");
    assert_eq!(fallback["cat"], "routing");
    assert_eq!(fallback["fields"]["from"], "cloud");
    assert_eq!(fallback["fields"]["kind"], "Server");
}

#[tokio::test]
async fn private_law_event_is_emitted() {
    let (local, _) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, cloud_calls) = scripted("cloud", vec![]);
    let model = routed(pair_policy(""), local, cloud).view(RouteTags::default().with_private(true));
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = tracer_into(&sink);
    tracer.in_scope(model.complete(&req())).await.unwrap();
    drop(tracer);
    let records = traced_records(&sink);
    let law = records
        .iter()
        .find(|r| r["t"] == "event" && r["name"] == "law.check")
        .expect("a law.check event");
    assert_eq!(law["cat"], "laws");
    assert_eq!(
        law["fields"]["law"],
        "private_plan_has_only_on_device_targets"
    );
    assert_eq!(law["fields"]["held"], true);
    assert_eq!(law["fields"]["private"], true);
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn battery_above_100_counts_as_full() {
    let device = DeviceState::new();
    device.set_battery_percent(Some(250));
    assert_eq!(device.battery_percent(), Some(100));
    assert_eq!(
        Signals::default()
            .with_battery_percent(Some(101))
            .battery_percent,
        Some(100)
    );
}

#[test]
fn context_limit_applies_to_remote_targets() {
    let policy = RoutePolicy::parse(
        "remote.toml",
        "name = \"remote\"\n[[target]]\nid = \"small\"\ncontext_tokens = 8192\n\
         [[target]]\nid = \"big\"\ncontext_tokens = 32768\n[[target]]\nid = \"open\"\n",
    )
    .unwrap();
    let bound = vec![
        BoundTarget::remote("small"),
        BoundTarget::remote("big"),
        BoundTarget::remote("open"),
    ];
    let tags = RouteTags::default();
    let long = Signals::default()
        .with_prompt_tokens(9_000)
        .with_max_tokens(0);
    assert_eq!(ids(&decide(&policy, &bound, &tags, &long)), ["big", "open"]);
    let exact = Signals::default()
        .with_prompt_tokens(8_000)
        .with_max_tokens(192);
    assert_eq!(
        ids(&decide(&policy, &bound, &tags, &exact)),
        ["small", "big", "open"]
    );
}

fn priced(local: Arc<dyn Model>, cloud: Arc<dyn Model>) -> RoutedModel {
    RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(1_000_000, 2_000_000))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .build()
        .unwrap()
}

#[tokio::test]
async fn a_reply_carries_the_cost_of_the_target_that_served_it() {
    let (local, _) = scripted("local", vec![Step::Reply(0), Step::Reply(0)]);
    let (cloud, _) = scripted(
        "cloud",
        vec![
            Step::Reply(0),
            Step::Fail(ProviderErrorKind::RateLimited),
            Step::Fail(ProviderErrorKind::RateLimited),
        ],
    );
    let model = priced(local, cloud);
    assert!(model.prices_replies());
    assert_eq!(model.price(), price(1_000_000, 2_000_000));
    let from_cloud = model.complete(&req()).await.unwrap();
    assert_eq!(text(&from_cloud), "cloud");
    assert_eq!(
        from_cloud.usage.cost_usd_micros, 30,
        "10 in at 1 USD/Mtok, 10 out at 2"
    );
    let from_device = model.complete(&req()).await.unwrap();
    assert_eq!(text(&from_device), "local");
    assert_eq!(from_device.usage.cost_usd_micros, 0, "the device served it");
    let streamed = model.stream(&req(), &mut |_| {}).await.unwrap();
    assert_eq!(text(&streamed), "local");
    assert_eq!(
        streamed.usage.cost_usd_micros, 0,
        "the device served the stream"
    );
}

use troupekit_providers::catalog::LongContextPrice;
use troupekit_providers::middleware::{MeteredModel, RetryModel, RetryPolicy};

/// Fails its first try after its provider reported 10 input and 10
/// output tokens, then answers with the same tokens, as a cut reply
/// retried by the same target does.
struct FailsOnceThenAnswers(AtomicUsize);

impl FailsOnceThenAnswers {
    fn next(&self) -> Result<CompletionResponse, FailedCall> {
        if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(cut_after_usage());
        }
        Ok(answer("cloud", 0))
    }
}

#[async_trait]
impl Model for FailsOnceThenAnswers {
    fn id(&self) -> &str {
        "cloud"
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.next().map_err(|failed| failed.error)
    }

    async fn stream(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.next().map_err(|failed| failed.error)
    }

    async fn complete_billed(
        &self,
        _: &CompletionRequest,
    ) -> Result<CompletionResponse, FailedCall> {
        self.next()
    }

    async fn stream_billed(
        &self,
        _: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, FailedCall> {
        self.next()
    }
}

fn retried_at(price: Price) -> Arc<dyn Model> {
    let tries = FailsOnceThenAnswers(AtomicUsize::new(0));
    let metered = MeteredModel::new(Box::new(tries), price);
    let policy = RetryPolicy {
        max_attempts: 2,
        base_delay_ms: 0,
        max_delay_ms: 0,
    };
    Arc::new(RetryModel::new(Box::new(metered), policy).unwrap())
}

fn declared_cloud(
    extra: &str,
    cloud: Arc<dyn Model>,
    price: Price,
) -> (RoutedModel, Arc<RecordingLedger>) {
    let ledger = Arc::new(RecordingLedger::default());
    let (local, _) = scripted("local", vec![]);
    let model = RoutedModel::builder(pair_policy(extra))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price)
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap();
    (model, ledger)
}

#[tokio::test]
async fn a_remote_target_metered_below_its_declared_price_bills_the_declared_price() {
    let declared = price(1_000_000, 2_000_000);
    let lower = price(1, 1);
    let cloud: Arc<dyn Model> = Arc::new(MeteredModel::new(Box::new(FailsBilled("cloud")), lower));
    let (model, ledger) = declared_cloud("[fallback]\non_error = false\n", cloud, declared);
    let failed = model.complete_billed(&req()).await.unwrap_err();
    assert_eq!(failed.usage.cost_usd_micros, 30, "10 in at 1, 10 out at 2");
    assert_eq!(ledger.costs(), [30]);

    let (model, ledger) = declared_cloud("", retried_at(lower), declared);
    let reply = model.complete(&req()).await.unwrap();
    assert_eq!(text(&reply), "cloud");
    assert_eq!(
        reply.usage.cost_usd_micros, 30,
        "the reply's own try at the declared price"
    );
    assert_eq!(ledger.costs(), [60], "the ledger bills both tries");

    let (model, ledger) = declared_cloud("", retried_at(lower), declared);
    let (reply, spent) = model.complete_split(&req()).await.unwrap();
    assert_eq!(
        (reply.usage.cost_usd_micros, spent.cost_usd_micros),
        (30, 30)
    );
    assert_eq!(ledger.costs(), [60]);

    let (model, ledger) = declared_cloud("", retried_at(lower), declared);
    let billed = model.complete_billed(&req()).await.unwrap();
    assert_eq!(
        billed.usage.cost_usd_micros, 60,
        "two tries of 30 at the declared price"
    );
    assert_eq!(ledger.costs(), [60]);

    let (model, ledger) = declared_cloud("", retried_at(lower), declared);
    let streamed = model.stream(&req(), &mut |_: &Delta| {}).await.unwrap();
    assert_eq!(streamed.usage.cost_usd_micros, 30);
    assert_eq!(ledger.costs(), [60]);
}

#[tokio::test]
async fn a_cheaper_long_context_rate_is_refused_at_build() {
    let declared = Price {
        long_context: Some(LongContextPrice {
            above_input_tokens: 15,
            input_usd_micros_per_mtok: 0,
            output_usd_micros_per_mtok: 0,
            cache_read_usd_micros_per_mtok: None,
            cache_write_usd_micros_per_mtok: None,
        }),
        ..price(1_000_000, 2_000_000)
    };
    let (local, _) = scripted("local", vec![]);
    let err = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", retried_at(price(1, 1)), declared)
        .build()
        .map(|_| ())
        .unwrap_err();
    assert!(matches!(err, RouteError::Bind { .. }), "{err}");
    assert!(err.to_string().contains("below its base price"), "{err}");
}

#[tokio::test]
async fn a_retried_target_metered_at_its_declared_price_bills_the_sum_of_its_tries() {
    let declared = Price {
        long_context: Some(LongContextPrice {
            above_input_tokens: 15,
            input_usd_micros_per_mtok: 4_000_000,
            output_usd_micros_per_mtok: 8_000_000,
            cache_read_usd_micros_per_mtok: None,
            cache_write_usd_micros_per_mtok: None,
        }),
        ..price(1_000_000, 2_000_000)
    };
    let summed = Usage {
        input_tokens: 20,
        output_tokens: 20,
        cost_usd_micros: 0,
        ..Default::default()
    };
    assert_eq!(
        declared.cost_usd_micros(&summed),
        240,
        "the sum priced as one long call"
    );
    let (model, ledger) = declared_cloud("", retried_at(declared), declared);
    let reply = model.complete(&req()).await.unwrap();
    assert_eq!(
        reply.usage.cost_usd_micros, 30,
        "a plain call returns the reply's own short try"
    );
    assert_eq!(
        ledger.costs(),
        [60],
        "the ledger bills two short tries of 30"
    );
    let (model, ledger) = declared_cloud("", retried_at(declared), declared);
    let billed = model.complete_billed(&req()).await.unwrap();
    assert_eq!(billed.usage.cost_usd_micros, 60, "two short tries of 30");
    assert_eq!(ledger.costs(), [60]);
}

/// A spend ledger whose next read, once armed, returns 0: the total a
/// plan read before another call settled.
#[derive(Default)]
struct LaggingRead {
    spend: RecordingLedger,
    lag: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl troupekit_core::store::UsageLedger for LaggingRead {
    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        if self.lag.swap(false, Ordering::SeqCst) {
            return Ok(0);
        }
        self.spend.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.spend.record(key, usage).await
    }
}

#[tokio::test]
async fn a_call_settled_after_a_plan_read_its_spend_still_holds_the_cap() {
    let ledger = Arc::new(LaggingRead::default());
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, cloud_calls) = scripted("cloud", vec![Step::Reply(0), Step::Reply(0)]);
    let cap = 1_000_000;
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(100_000_000_000, 0))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap();
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(ledger.spend.costs(), [cap], "10 in at the price is the cap");
    ledger.lag.store(true, Ordering::SeqCst);
    assert_eq!(
        text(&model.complete(&req()).await.unwrap()),
        "local",
        "the plan read 0, and admission read the spend again"
    );
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 1);
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
    assert_eq!(ledger.spend.costs().iter().sum::<u64>(), cap);
}

/// A spend ledger whose first two writes fail and whose third read waits
/// until released, then returns the total written by then.
#[derive(Default)]
struct SlowThirdRead {
    total: Mutex<u64>,
    reads: AtomicUsize,
    writes: AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl troupekit_core::store::UsageLedger for SlowThirdRead {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        if self.reads.fetch_add(1, Ordering::SeqCst) == 2 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(*self.total.lock().unwrap())
    }

    async fn record(&self, _: &str, usage: Usage) -> Result<(), troupekit_core::error::CoreError> {
        if self.writes.fetch_add(1, Ordering::SeqCst) < 2 {
            return Err(troupekit_core::error::CoreError::Store("disk full".into()));
        }
        *self.total.lock().unwrap() += usage.cost_usd_micros;
        Ok(())
    }
}

#[tokio::test]
async fn a_flush_during_a_spend_read_never_counts_parked_spend_twice() {
    let ledger = Arc::new(SlowThirdRead::default());
    let (local, _) = scripted("local", vec![Step::Reply(0), Step::Reply(0)]);
    let replies = vec![Step::Reply(600_000), Step::Reply(0), Step::Reply(0)];
    let (cloud, _) = scripted("cloud", replies);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, Price::FREE)
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap();
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(*ledger.total.lock().unwrap(), 0, "600_000 is parked");
    let reader = model.view(RouteTags::default());
    let reader = tokio::spawn(async move { reader.complete(&req()).await });
    ledger.entered.notified().await;
    let wait = std::time::Duration::from_millis(200);
    let flushed = tokio::time::timeout(wait, model.complete(&req())).await;
    assert!(
        flushed.is_err(),
        "the flusher waits while the reader holds the ledger"
    );
    assert_eq!(
        *ledger.total.lock().unwrap(),
        0,
        "no write lands during the read"
    );
    ledger.release.notify_one();
    assert_eq!(
        text(&reader.await.unwrap().unwrap()),
        "cloud",
        "600_000 counted once stays under the 1_000_000 cap"
    );
}

/// A spend ledger whose first write commits and then waits until
/// released, as a blocking database write whose caller stopped waiting.
#[derive(Default)]
struct SlowFirstCommit {
    total: Mutex<u64>,
    writes: AtomicUsize,
    committed: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl troupekit_core::store::UsageLedger for SlowFirstCommit {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(*self.total.lock().unwrap())
    }

    async fn record(&self, _: &str, usage: Usage) -> Result<(), troupekit_core::error::CoreError> {
        *self.total.lock().unwrap() += usage.cost_usd_micros;
        if self.writes.fetch_add(1, Ordering::SeqCst) == 0 {
            self.committed.notify_one();
            self.release.notified().await;
        }
        Ok(())
    }
}

#[tokio::test]
async fn a_call_cancelled_during_its_spend_write_is_written_once() {
    let ledger = Arc::new(SlowFirstCommit::default());
    let (local, _) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, _) = scripted("cloud", vec![Step::Reply(600_000), Step::Reply(0)]);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, Price::FREE)
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap();
    let request = req();
    tokio::select! {
        _ = model.complete(&request) => panic!("the first write is still waiting"),
        () = ledger.committed.notified() => {}
    }
    ledger.release.notify_one();
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(
        *ledger.total.lock().unwrap(),
        600_000,
        "the committed write is not written again"
    );
}

/// A spend ledger whose read number `gate` (from 0) says it has started
/// and waits until released, as a slow database read.
struct GatedRead {
    gate: usize,
    total: Mutex<u64>,
    reads: AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl GatedRead {
    fn at(gate: usize) -> Arc<GatedRead> {
        Arc::new(GatedRead {
            gate,
            total: Mutex::new(0),
            reads: AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        })
    }

    fn total(&self) -> u64 {
        *self.total.lock().unwrap()
    }
}

#[async_trait]
impl troupekit_core::store::UsageLedger for GatedRead {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        if self.reads.fetch_add(1, Ordering::SeqCst) == self.gate {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(self.total())
    }

    async fn record(&self, _: &str, usage: Usage) -> Result<(), troupekit_core::error::CoreError> {
        *self.total.lock().unwrap() += usage.cost_usd_micros;
        Ok(())
    }
}

/// A remote model whose first call says it has started and waits until
/// released; every call answers "cloud" at `cost`.
struct GatedCloud {
    cost: u64,
    calls: AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl GatedCloud {
    fn costing(cost: u64) -> Arc<GatedCloud> {
        Arc::new(GatedCloud {
            cost,
            calls: AtomicUsize::new(0),
            entered: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        })
    }
}

#[async_trait]
impl Model for GatedCloud {
    fn id(&self) -> &str {
        "cloud"
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(answer("cloud", self.cost))
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

fn gated_pair(ledger: Arc<GatedRead>, cloud: Arc<GatedCloud>, cloud_price: Price) -> RoutedModel {
    let (local, _) = scripted("local", vec![Step::Reply(0), Step::Reply(0)]);
    RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, cloud_price)
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger)
        .build()
        .unwrap()
}

#[tokio::test]
async fn a_charge_settled_during_a_spend_read_is_written_without_another_request() {
    let ledger = GatedRead::at(2);
    let cloud = GatedCloud::costing(600_000);
    let model = gated_pair(ledger.clone(), cloud.clone(), Price::FREE);
    let remote = model.view(RouteTags::default());
    let remote = tokio::spawn(async move { remote.complete(&req()).await });
    cloud.entered.notified().await;
    let small = model.view(RouteTags::default().with_tier("small"));
    let small = tokio::spawn(async move { small.complete(&req()).await });
    ledger.entered.notified().await;
    cloud.release.notify_one();
    let wait = std::time::Duration::from_secs(5);
    let reply = tokio::time::timeout(wait, remote)
        .await
        .expect("the remote call returns while a read holds the ledger")
        .unwrap()
        .unwrap();
    assert_eq!(text(&reply), "cloud");
    ledger.release.notify_one();
    assert_eq!(text(&small.await.unwrap().unwrap()), "local");
    for _ in 0..500 {
        if ledger.total() == 600_000 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(
        ledger.total(),
        600_000,
        "the parked charge is written once the read ends, with no other request"
    );
}

/// A spend ledger whose reads never return, as a remote database that
/// stopped answering.
struct StuckRead;

#[async_trait]
impl troupekit_core::store::UsageLedger for StuckRead {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        std::future::pending().await
    }

    async fn record(&self, _: &str, _: Usage) -> Result<(), troupekit_core::error::CoreError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_private_request_never_waits_on_the_remote_spend_ledger() {
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let (cloud, cloud_calls) = scripted("cloud", vec![]);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(1, 2))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(Arc::new(StuckRead))
        .build()
        .unwrap();
    let private = model.view(RouteTags::default().with_private(true));
    let wait = std::time::Duration::from_secs(5);
    let reply = tokio::time::timeout(wait, private.complete(&req()))
        .await
        .expect("a private request routes without reading remote spend")
        .unwrap();
    assert_eq!(text(&reply), "local");
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_charge_cancelled_during_an_admission_still_holds_the_cap() {
    let ledger = GatedRead::at(3);
    let cloud = GatedCloud::costing(0);
    let cap_per_call = price(100_000_000_000, 0);
    let model = gated_pair(ledger.clone(), cloud.clone(), cap_per_call);
    let first = model.view(RouteTags::default());
    let first = tokio::spawn(async move { first.complete(&req()).await });
    cloud.entered.notified().await;
    let second = model.view(RouteTags::default());
    let second = tokio::spawn(async move { second.complete(&req()).await });
    ledger.entered.notified().await;
    cloud.release.notify_one();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    ledger.release.notify_one();
    let reply = second.await.unwrap().unwrap();
    assert_eq!(
        text(&reply),
        "local",
        "the cancelled call's parked charge holds the cap once its reservation is gone"
    );
    assert_eq!(cloud.calls.load(Ordering::SeqCst), 1);
}

/// A spend ledger whose reads always fail, like a store that is down.
struct DownLedger;

#[async_trait]
impl troupekit_core::store::UsageLedger for DownLedger {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Err(troupekit_core::error::CoreError::Store(
            "store is down".into(),
        ))
    }

    async fn record(&self, _: &str, _: Usage) -> Result<(), troupekit_core::error::CoreError> {
        Ok(())
    }
}

fn cloud_only(
    cloud: Arc<dyn Model>,
    ledger: Arc<dyn troupekit_core::store::UsageLedger>,
) -> RoutedModel {
    let policy = RoutePolicy::parse(
        "r.toml",
        "name = \"r\"\n[[target]]\nid = \"cloud\"\n[budget]\ncloud_usd_per_day = 1.0\n",
    )
    .unwrap();
    RoutedModel::builder(policy)
        .remote("cloud", cloud, price(1, 2))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger)
        .build()
        .unwrap()
}

#[tokio::test]
async fn a_spent_daily_cap_at_planning_is_not_retried() {
    let (cloud, cloud_calls) = scripted("cloud", vec![]);
    let model = cloud_only(cloud, ScriptedLedger::new(vec![1_000_000], None));
    let err = model.complete(&req()).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::BadRequest, "{err}");
    assert!(
        !err.is_retryable(),
        "a spent daily cap holds until the next day"
    );
    assert!(err.message.starts_with("no route: "), "{err}");
    assert!(err.message.contains("budget"), "{err}");
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_daily_cap_spent_after_planning_is_not_retried() {
    let (cloud, cloud_calls) = scripted("cloud", vec![]);
    let model = cloud_only(cloud, ScriptedLedger::new(vec![0, 1_000_000], None));
    let err = model.stream(&req(), &mut |_: &Delta| {}).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::BadRequest, "{err}");
    assert!(!err.is_retryable());
    assert!(err.message.contains("cloud_usd_per_day"), "{err}");
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn an_unread_daily_spend_stays_retryable() {
    let (cloud, cloud_calls) = scripted("cloud", vec![]);
    let model = cloud_only(cloud, Arc::new(DownLedger));
    let err = model.complete(&req()).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Network, "{err}");
    assert!(err.is_retryable(), "the ledger may answer on the next try");
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 0);
}

/// One spend store that keeps holds, shared by several ledger handles as
/// processes on one file would share it. It keeps one total and one set
/// of holds whatever the key, since every handle routes under one policy.
#[derive(Default)]
struct HoldStore {
    total: u64,
    holds: std::collections::BTreeMap<u64, u64>,
    next: u64,
}

#[derive(Clone, Default)]
struct HoldHandle(Arc<Mutex<HoldStore>>);

#[async_trait]
impl troupekit_core::store::UsageLedger for HoldHandle {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(self.0.lock().unwrap().total)
    }

    async fn record(&self, _: &str, usage: Usage) -> Result<(), troupekit_core::error::CoreError> {
        self.0.lock().unwrap().total += usage.cost_usd_micros;
        Ok(())
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        assert!(amount > 0);
        let mut store = self.0.lock().unwrap();
        let held: u64 = store.holds.values().sum();
        for (at, (_, max)) in caps.iter().enumerate() {
            if store.total + held + amount > *max {
                return Ok(troupekit_core::store::Hold::Crossed(at));
            }
        }
        store.next += 1;
        let id = store.next;
        store.holds.insert(id, amount);
        Ok(troupekit_core::store::Hold::Held(id))
    }

    async fn held(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(self.0.lock().unwrap().holds.values().sum())
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        self.0.lock().unwrap().holds.remove(&id);
        Ok(())
    }
}

/// A cloud model that signals `entered` and then waits for `gate` before
/// it answers, so a test can keep one call in flight.
struct HeldCloud {
    entered: tokio::sync::Notify,
    gate: tokio::sync::Semaphore,
    calls: AtomicUsize,
}

#[async_trait]
impl Model for HeldCloud {
    fn id(&self) -> &str {
        "cloud"
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.entered.notify_one();
        let _open = self.gate.acquire().await.unwrap();
        Ok(answer("cloud", 1))
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

#[tokio::test]
async fn a_cloud_call_held_by_another_store_handle_takes_the_last_room() {
    let store = HoldHandle::default();
    store.0.lock().unwrap().total = 999_999;
    let cloud = Arc::new(HeldCloud {
        entered: tokio::sync::Notify::new(),
        gate: tokio::sync::Semaphore::new(0),
        calls: AtomicUsize::new(0),
    });
    let first = cloud_only(cloud.clone(), Arc::new(store.clone()));
    let second = cloud_only(cloud.clone(), Arc::new(store.clone()));
    let request = req();
    let running = first.complete(&request);
    tokio::pin!(running);
    tokio::select! {
        done = &mut running => panic!("the first call ended with the gate shut: {done:?}"),
        () = cloud.entered.notified() => {}
    }
    let refused = tokio::time::timeout(std::time::Duration::from_secs(10), second.complete(&req()))
        .await
        .expect("the second handle reached the cloud: the first call's hold was not seen")
        .unwrap_err();
    assert_eq!(refused.kind, ProviderErrorKind::RateLimited, "{refused}");
    assert!(refused.message.contains("in-flight"), "{refused}");
    assert_eq!(cloud.calls.load(Ordering::SeqCst), 1);
    cloud.gate.add_permits(1);
    assert_eq!(text(&running.await.unwrap()), "cloud");
    let left = store.0.lock().unwrap();
    assert!(left.holds.is_empty(), "a charged call releases its hold");
    assert!(
        left.total > 999_999,
        "the call's spend was written before the release"
    );
}

#[tokio::test]
async fn a_cloud_call_that_spent_nothing_releases_its_store_hold() {
    let store = HoldHandle::default();
    let (cloud, cloud_calls) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Auth)]);
    let model = cloud_only(cloud, Arc::new(store.clone()));
    let err = model.complete(&req()).await.unwrap_err();
    assert_eq!(err.kind, ProviderErrorKind::Auth);
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 1);
    let left = store.0.lock().unwrap();
    assert!(
        left.holds.is_empty(),
        "a failed call with no usage holds nothing"
    );
    assert_eq!(left.total, 0, "a refused call records no spend");
}

/// A hold store whose first `release` signals `entered` and then waits
/// for `gate`, so a test can cancel a call while its release is pending.
struct SlowRelease {
    store: HoldHandle,
    entered: tokio::sync::Notify,
    gate: tokio::sync::Semaphore,
    releases: AtomicUsize,
}

#[async_trait]
impl troupekit_core::store::UsageLedger for SlowRelease {
    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.store.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.store.record(key, usage).await
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        self.store.hold(caps, amount).await
    }

    async fn held(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.store.held(key).await
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        if self.releases.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            let _open = self.gate.acquire().await.unwrap();
        }
        self.store.release(id).await
    }
}

#[tokio::test]
async fn a_call_cancelled_during_its_hold_release_still_releases_the_hold() {
    use troupekit_core::store::UsageLedger;
    let store = HoldHandle::default();
    let slow = Arc::new(SlowRelease {
        store: store.clone(),
        entered: tokio::sync::Notify::new(),
        gate: tokio::sync::Semaphore::new(0),
        releases: AtomicUsize::new(0),
    });
    let (cloud, _) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Auth)]);
    let model = cloud_only(cloud, slow.clone());
    let request = req();
    {
        let call = model.complete(&request);
        tokio::pin!(call);
        tokio::select! {
            done = &mut call => panic!("the call ended with the release shut: {done:?}"),
            () = slow.entered.notified() => {}
        }
        assert_eq!(store.0.lock().unwrap().holds.len(), 1);
    }
    for _ in 0..100 {
        if store.0.lock().unwrap().holds.is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        store.0.lock().unwrap().holds.is_empty(),
        "a call cancelled during its release kept its hold until expiry"
    );
    assert_eq!(slow.releases.load(Ordering::SeqCst), 2);
    assert_eq!(store.period_total("any").await.unwrap(), 0);
}

#[tokio::test]
async fn a_failed_remote_call_bills_the_search_allowance() {
    use troupekit_core::tool::{HostedTool, ToolSpec};
    let hosted = HostedTool::WebSearch { max_uses: 2 };
    let mut search = req();
    search.tools = vec![ToolSpec {
        name: hosted.name().into(),
        description: "d".into(),
        schema: serde_json::json!({"type": "object"}),
        hosted: Some(hosted),
    }];
    for stream in [false, true] {
        let ledger = Arc::new(RecordingLedger::default());
        let (local, _) = scripted("local", vec![]);
        let cloud: Arc<dyn Model> = Arc::new(FailsBilled("cloud"));
        let model = RoutedModel::builder(pair_policy("[fallback]\non_error = false\n"))
            .on_device("local", local, Price::FREE)
            .remote(
                "cloud",
                cloud,
                Price {
                    search_usd_micros: 10_000,
                    ..price(1_000_000, 2_000_000)
                },
            )
            .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
            .ledger(ledger.clone())
            .build()
            .unwrap();
        let failed = if stream {
            model.stream_billed(&search, &mut |_: &Delta| {}).await
        } else {
            model.complete_billed(&search).await
        }
        .unwrap_err();
        assert_eq!(failed.usage.cost_usd_micros, 30 + 20_000, "stream {stream}");
        assert_eq!(ledger.costs(), [30 + 20_000], "stream {stream}");
    }
}

/// A spend store that keeps holds and records a held call's spend at most
/// once per hold, as `SqliteStore::record_held` does, and whose first write
/// lands and then reports an error, as a write whose answer was lost does.
#[derive(Default)]
struct LostAnswer {
    store: HoldingLedger,
    writes: AtomicUsize,
    recorded: Mutex<std::collections::BTreeSet<u64>>,
}

impl LostAnswer {
    /// Reports the first write as failed after it landed. Output: the
    /// result the write returns.
    fn answer(&self) -> Result<(), troupekit_core::error::CoreError> {
        if self.writes.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(troupekit_core::error::CoreError::Store(
                "connection reset".into(),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl troupekit_core::store::UsageLedger for LostAnswer {
    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.store.period_total(key).await
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.store.record(key, usage).await?;
        self.answer()
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        self.store.hold(caps, amount).await
    }

    async fn held(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        self.store.held(key).await
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        self.store.release(id).await
    }

    async fn record_held(
        &self,
        key: &str,
        usage: Usage,
        hold: u64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        if self.recorded.lock().unwrap().insert(hold) {
            self.store.release(hold).await?;
            self.store.record(key, usage).await?;
        }
        self.answer()
    }
}

#[tokio::test]
async fn held_spend_whose_write_answer_was_lost_is_recorded_once() {
    let ledger = Arc::new(LostAnswer::default());
    let (cloud, cloud_calls) = scripted("cloud", vec![Step::Reply(300), Step::Reply(300)]);
    let model = cloud_only(cloud, ledger.clone());
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(
        ledger.writes.load(Ordering::SeqCst),
        1,
        "the first write landed and failed"
    );
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *ledger.store.total.lock().unwrap(),
        600,
        "a parked write retried after it landed counted twice"
    );
    assert!(
        ledger.store.holds.lock().unwrap().is_empty(),
        "every charged call's hold ended"
    );
}

/// A spend store whose holds each hold one key, as `SqliteStore`'s do:
/// `record_held` adds the spend once, only under the key a live hold holds.
/// `same_id` makes every hold return id 1, the first `failures` writes are
/// refused, `at_hold` keeps the total each hold saw, and `keep_released`
/// keeps a released hold holding no key, so it records nothing after.
#[derive(Default)]
struct KeyedHolds {
    totals: Mutex<std::collections::BTreeMap<String, u64>>,
    holds: Mutex<std::collections::BTreeMap<u64, (String, u64)>>,
    next: AtomicUsize,
    same_id: bool,
    failures: AtomicUsize,
    at_hold: Mutex<Vec<u64>>,
    keep_released: bool,
}

impl KeyedHolds {
    /// Sums the spend recorded under every key. Output: the sum.
    fn total(&self) -> u64 {
        self.totals.lock().unwrap().values().sum()
    }

    /// Refuses the write while `failures` is above 0, counting it down.
    /// Output: the error, or `Ok` to let the write land.
    fn refuse(&self) -> Result<(), troupekit_core::error::CoreError> {
        if take_refusal(&self.failures) {
            return Err(troupekit_core::error::CoreError::Store("disk full".into()));
        }
        Ok(())
    }
}

#[async_trait]
impl troupekit_core::store::UsageLedger for KeyedHolds {
    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(self.totals.lock().unwrap().get(key).copied().unwrap_or(0))
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.refuse()?;
        *self.totals.lock().unwrap().entry(key.into()).or_default() += usage.cost_usd_micros;
        Ok(())
    }

    async fn hold(
        &self,
        caps: &[(&str, u64)],
        amount: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        assert_eq!(caps.len(), 1, "a route holds under its day key");
        let id = if self.same_id {
            1
        } else {
            self.next.fetch_add(1, Ordering::SeqCst) as u64 + 1
        };
        self.at_hold.lock().unwrap().push(self.total());
        let key = caps[0].0.to_string();
        self.holds.lock().unwrap().insert(id, (key, amount));
        Ok(troupekit_core::store::Hold::Held(id))
    }

    async fn held(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        let holds = self.holds.lock().unwrap();
        Ok(holds
            .values()
            .filter(|(k, _)| k == key)
            .map(|(_, a)| a)
            .sum())
    }

    async fn release(&self, id: u64) -> Result<(), troupekit_core::error::CoreError> {
        let mut holds = self.holds.lock().unwrap();
        match holds.get_mut(&id) {
            Some((key, _)) if self.keep_released => key.clear(),
            _ => {
                holds.remove(&id);
            }
        }
        Ok(())
    }

    async fn record_held(
        &self,
        key: &str,
        usage: Usage,
        hold: u64,
    ) -> Result<(), troupekit_core::error::CoreError> {
        self.refuse()?;
        let mut holds = self.holds.lock().unwrap();
        match holds.get(&hold) {
            Some((held, _)) if held == key => {
                holds.remove(&hold);
            }
            Some(_) => return Ok(()),
            None => {}
        }
        *self.totals.lock().unwrap().entry(key.into()).or_default() += usage.cost_usd_micros;
        Ok(())
    }
}

/// A cloud model whose call ends on the next UTC day: it moves `clock` a
/// day on before it answers.
struct PastMidnight(Arc<FixedClock>);

#[async_trait]
impl Model for PastMidnight {
    fn id(&self) -> &str {
        "cloud"
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        self.0.advance(86_400_000);
        Ok(answer("cloud", 300))
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

#[tokio::test]
async fn held_spend_of_a_call_that_ends_on_the_next_day_is_recorded() {
    let ledger = Arc::new(KeyedHolds::default());
    let clock = Arc::new(FixedClock::new(1_800_000_000_000));
    let policy = RoutePolicy::parse(
        "r.toml",
        "name = \"r\"\n[[target]]\nid = \"cloud\"\n[budget]\ncloud_usd_per_day = 1.0\n",
    )
    .unwrap();
    let model = RoutedModel::builder(policy)
        .remote("cloud", Arc::new(PastMidnight(clock.clone())), price(1, 2))
        .clock(clock)
        .ledger(ledger.clone())
        .build()
        .unwrap();
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(
        ledger.total(),
        300,
        "spend written under a key its hold never held was dropped"
    );
    assert!(ledger.holds.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_ledger_that_reuses_a_parked_hold_id_records_both_calls() {
    let ledger = Arc::new(KeyedHolds {
        same_id: true,
        failures: AtomicUsize::new(3),
        ..KeyedHolds::default()
    });
    let (cloud, cloud_calls) = scripted("cloud", vec![Step::Reply(300), Step::Reply(200)]);
    let model = cloud_only(cloud, ledger.clone());
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(ledger.total(), 0, "the first write failed and stays parked");
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        *ledger.at_hold.lock().unwrap(),
        [0, 0],
        "the second hold reused id 1 while the first call's spend was parked"
    );
    assert_eq!(ledger.total(), 500, "a reused hold id lost a call's spend");
}

/// A cloud model whose first reply costs 300 and whose later replies use
/// nothing, so their charge costs 0.
#[derive(Default)]
struct ThenFree(AtomicUsize);

#[async_trait]
impl Model for ThenFree {
    fn id(&self) -> &str {
        "cloud"
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let mut reply = answer("cloud", 300);
        if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
            reply.usage = Usage::default();
        }
        Ok(reply)
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

#[tokio::test]
async fn a_free_call_on_a_reused_parked_hold_id_keeps_the_first_spend() {
    let ledger = Arc::new(KeyedHolds {
        same_id: true,
        failures: AtomicUsize::new(4),
        keep_released: true,
        ..KeyedHolds::default()
    });
    let cloud = Arc::new(ThenFree::default());
    let model = cloud_only(cloud.clone(), ledger.clone());
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(ledger.total(), 0, "every write so far was refused");
    assert_eq!(
        ledger.at_hold.lock().unwrap()[..],
        [0, 0],
        "the free call reused id 1 while the first call's spend was parked"
    );
    assert_eq!(text(&model.complete(&req()).await.unwrap()), "cloud");
    assert_eq!(cloud.0.load(Ordering::SeqCst), 3);
    assert_eq!(
        ledger.total(),
        300,
        "the free call released the parked hold, so its spend recorded nothing"
    );
}

/// A ledger that keeps no holds and whose second `hold` call signals
/// `entered`, then waits for `release`, so a test acts while an
/// admission waits on the store. Records add up the cost.
#[derive(Default)]
struct SlowHold {
    total: Mutex<u64>,
    holds: AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl troupekit_core::store::UsageLedger for SlowHold {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(*self.total.lock().unwrap())
    }

    async fn record(&self, _: &str, usage: Usage) -> Result<(), troupekit_core::error::CoreError> {
        *self.total.lock().unwrap() += usage.cost_usd_micros;
        Ok(())
    }

    async fn hold(
        &self,
        _: &[(&str, u64)],
        _: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        if self.holds.fetch_add(1, Ordering::SeqCst) == 1 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(troupekit_core::store::Hold::Unsupported)
    }
}

/// A cloud model whose first call signals `entered`, waits for
/// `release` and reports `cost`; later calls report `cost` at once.
#[derive(Default)]
struct CostlyGated {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    calls: AtomicUsize,
    cost: u64,
}

#[async_trait]
impl Model for CostlyGated {
    fn id(&self) -> &str {
        "cloud"
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            self.entered.notify_one();
            self.release.notified().await;
        }
        Ok(answer("cloud", self.cost))
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

#[tokio::test]
async fn a_charge_cancelled_while_an_admission_waits_on_the_store_is_counted() {
    let ledger = Arc::new(SlowHold::default());
    let cloud = Arc::new(CostlyGated {
        cost: 2_000_000,
        ..CostlyGated::default()
    });
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let model = Arc::new(
        RoutedModel::builder(pair_policy(""))
            .on_device("local", local, Price::FREE)
            .remote("cloud", cloud.clone(), price(1, 2))
            .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
            .ledger(ledger.clone())
            .build()
            .unwrap(),
    );
    let first = tokio::spawn({
        let model = model.clone();
        async move { model.complete(&req()).await }
    });
    cloud.entered.notified().await;
    let second = tokio::spawn({
        let model = model.clone();
        async move { model.complete(&req()).await }
    });
    ledger.entered.notified().await;
    cloud.release.notify_one();
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    first.abort();
    assert!(
        first.await.unwrap_err().is_cancelled(),
        "the first call's charge waits on the admission lock"
    );
    ledger.release.notify_one();
    let second = tokio::time::timeout(std::time::Duration::from_secs(5), second)
        .await
        .expect("the second call ended")
        .unwrap()
        .unwrap();
    assert_eq!(
        text(&second),
        "local",
        "the cancelled charge parked a cost past the cap, and the cloud call started anyway"
    );
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
    assert_eq!(cloud.calls.load(Ordering::SeqCst), 1);
}

/// A store that holds every call and whose `release` always fails, as a
/// store does when another process keeps it locked. Counts releases.
#[derive(Default)]
struct StuckRelease {
    holds: AtomicUsize,
    releases: AtomicUsize,
}

#[async_trait]
impl troupekit_core::store::UsageLedger for StuckRelease {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(0)
    }

    async fn record(&self, _: &str, _: Usage) -> Result<(), troupekit_core::error::CoreError> {
        Ok(())
    }

    async fn hold(
        &self,
        _: &[(&str, u64)],
        _: u64,
    ) -> Result<troupekit_core::store::Hold, troupekit_core::error::CoreError> {
        let id = self.holds.fetch_add(1, Ordering::SeqCst) as u64 + 1;
        Ok(troupekit_core::store::Hold::Held(id))
    }

    async fn release(&self, _: u64) -> Result<(), troupekit_core::error::CoreError> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        Err(troupekit_core::error::CoreError::Store("locked".into()))
    }
}

#[tokio::test]
async fn a_failed_release_of_a_route_store_hold_is_traced() {
    let ledger = Arc::new(StuckRelease::default());
    let (local, _) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Auth)]);
    let model = RoutedModel::builder(pair_policy("[fallback]\non_error = false\n"))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, price(1_000_000, 2_000_000))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = tracer_into(&sink);
    let failed = tracer.in_scope(model.complete_billed(&req())).await;
    drop(tracer);
    assert_eq!(failed.unwrap_err().usage, Usage::default());
    assert_eq!(ledger.holds.load(Ordering::SeqCst), 1);
    assert_eq!(ledger.releases.load(Ordering::SeqCst), 1);
    let law = traced_records(&sink)
        .into_iter()
        .find(|r| r["name"] == "law.check" && r["fields"]["law"] == "route_hold_released")
        .expect("the failed release of the call's store hold is traced");
    assert_eq!(law["fields"]["held"], false);
}

#[test]
fn a_failed_release_of_a_cancelled_call_s_store_hold_is_traced() {
    let ledger = Arc::new(StuckRelease::default());
    let cloud = Arc::new(HeldCloud {
        entered: tokio::sync::Notify::new(),
        gate: tokio::sync::Semaphore::new(0),
        calls: AtomicUsize::new(0),
    });
    let model = cloud_only(cloud.clone(), ledger.clone());
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = tracer_into(&sink);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        tracer
            .in_scope(async {
                let request = req();
                let call = model.complete(&request);
                tokio::pin!(call);
                tokio::select! {
                    done = &mut call => panic!("the call ended with the gate shut: {done:?}"),
                    () = cloud.entered.notified() => {}
                }
                assert_eq!(ledger.releases.load(Ordering::SeqCst), 0);
            })
            .await;
        for _ in 0..100 {
            if ledger.releases.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    });
    drop(tracer);
    assert_eq!(ledger.holds.load(Ordering::SeqCst), 1);
    assert_eq!(ledger.releases.load(Ordering::SeqCst), 1);
    let laws: Vec<_> = traced_records(&sink)
        .into_iter()
        .filter(|r| r["name"] == "law.check" && r["fields"]["law"] == "route_hold_released")
        .collect();
    assert_eq!(
        laws.len(),
        1,
        "the failed release in the drop task is traced"
    );
    assert_eq!(laws[0]["fields"]["held"], false);
    assert_eq!(laws[0]["fields"]["reason"], "store");
    assert_eq!(laws[0]["level"], "error");
}

#[test]
fn a_dropped_call_records_its_failed_release_in_its_own_trace() {
    let ledger = Arc::new(StuckRelease::default());
    let cloud = Arc::new(HeldCloud {
        entered: tokio::sync::Notify::new(),
        gate: tokio::sync::Semaphore::new(0),
        calls: AtomicUsize::new(0),
    });
    let model = cloud_only(cloud.clone(), ledger.clone());
    let own = Arc::new(troupekit_trace::MemorySink::default());
    let other = Arc::new(troupekit_trace::MemorySink::default());
    let (own_tracer, other_tracer) = (tracer_into(&own), tracer_into(&other));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let request = req();
        let mut call = model.complete(&request);
        own_tracer
            .in_scope(async {
                tokio::select! {
                    done = &mut call => panic!("the call ended with the gate shut: {done:?}"),
                    () = cloud.entered.notified() => {}
                }
            })
            .await;
        other_tracer.in_scope(async move { drop(call) }).await;
        for _ in 0..100 {
            if ledger.releases.load(Ordering::SeqCst) == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
    });
    drop(own_tracer);
    drop(other_tracer);
    assert_eq!(ledger.releases.load(Ordering::SeqCst), 1);
    let releases = |sink: &troupekit_trace::MemorySink| {
        let records = traced_records(sink).into_iter();
        records
            .filter(|r| r["fields"]["law"] == "route_hold_released")
            .count()
    };
    assert_eq!(releases(&other), 0, "nothing in the dropper's trace");
    assert_eq!(
        releases(&own),
        1,
        "the failed release is in the call's trace"
    );
    let last = traced_records(&own).pop().unwrap();
    assert_eq!(last["t"], "footer", "the release left the trace closed");
}

#[test]
fn a_remote_price_billing_cannot_bound_is_refused_at_build() {
    let (local, _) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![]);
    let bad = Price {
        cache_read_usd_micros_per_mtok: Some(9),
        ..price(1, 2)
    };
    let err = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud, bad)
        .build()
        .map(|_| ())
        .unwrap_err();
    assert!(matches!(err, RouteError::Bind { .. }), "{err}");
}

fn cache_priced(price: Price, write: u64, permille: Option<u64>) -> Price {
    Price {
        cache_write_usd_micros_per_mtok: Some(
            troupekit_providers::CacheWritePrice::new(write, permille).unwrap(),
        ),
        ..price
    }
}

#[test]
fn a_route_view_prices_every_usage_at_least_as_high_as_each_target() {
    use troupekit_providers::catalog::LongContextPrice;
    let sol = cache_priced(price(5_000_000, 30_000_000), 6_250_000, Some(2500));
    let tiered = Price {
        long_context: Some(LongContextPrice {
            above_input_tokens: 200_000,
            input_usd_micros_per_mtok: 4_000_000,
            output_usd_micros_per_mtok: 45_000_000,
            cache_read_usd_micros_per_mtok: Some(1_000_000),
            cache_write_usd_micros_per_mtok: Some(5_000_000),
        }),
        cache_read_usd_micros_per_mtok: Some(500_000),
        ..cache_priced(price(3_000_000, 15_000_000), 3_750_000, Some(1000))
    };
    let (local, _) = scripted("local", vec![]);
    let (cloud, _) = scripted("cloud", vec![]);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, sol)
        .remote("cloud", cloud, tiered)
        .build()
        .unwrap();
    let view = model.price();
    let shapes = |input: u64| {
        [
            Usage {
                input_tokens: input,
                output_tokens: 1000,
                ..Default::default()
            },
            Usage {
                input_tokens: input,
                cache_write_tokens: input,
                output_tokens: 1000,
                ..Default::default()
            },
            Usage {
                input_tokens: input,
                cache_write_tokens: input,
                cache_write_1h_tokens: input,
                output_tokens: 1000,
                ..Default::default()
            },
            Usage {
                input_tokens: input,
                cache_read_tokens: input / 2,
                cache_write_tokens: input / 2,
                cache_write_1h_tokens: input / 4,
                output_tokens: 1000,
                ..Default::default()
            },
        ]
    };
    for input in [0, 1_000, 200_000, 200_001, 300_000, 1_000_000] {
        for usage in shapes(input) {
            for target in [sol, tiered] {
                assert!(
                    view.cost_usd_micros(&usage) >= target.cost_usd_micros(&usage),
                    "{usage:?}"
                );
                assert!(
                    view.worst_case_cost_usd_micros(&usage)
                        >= target.worst_case_cost_usd_micros(&usage),
                    "{usage:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_metered_route_reserves_the_free_local_target_after_a_counted_failure() {
    let policy = RoutePolicy::parse(
        "office.toml",
        "name = \"office\"\ndefault = \"cloud\"\norder = [\"cloud\", \"local\"]\n[[target]]\nid = \"cloud\"\n[[target]]\nid = \"local\"\n[fallback]\non_error = true\n",
    )
    .unwrap();
    let (cloud, cloud_calls) = scripted("cloud", vec![Step::Fail(ProviderErrorKind::Server)]);
    let (local, local_calls) = scripted("local", vec![Step::Reply(0)]);
    let route = RoutedModel::builder(policy)
        .on_device("local", Arc::new(ZeroFailures(local)), Price::FREE)
        .remote("cloud", cloud, price(1, 2))
        .build()
        .unwrap();
    let metered = MeteredModel::new(Box::new(route), price(1, 2));
    let request = req();
    let extra = metered.extra_calls(&request);
    assert_eq!(
        extra, 1,
        "the cloud try and the free local reply are both reserved through the meter"
    );
    let reply = metered.complete_billed(&request).await.unwrap();
    assert_eq!(cloud_calls.load(Ordering::SeqCst), 1);
    assert_eq!(local_calls.load(Ordering::SeqCst), 1);
    let bound = u64::from(request.max_tokens);
    assert!(
        reply.usage.output_tokens > 10,
        "the reply carries the cloud failure's tokens as well as the local reply's"
    );
    assert!(
        reply.usage.output_tokens <= u64::from(extra + 1) * bound,
        "the reply bills more tries than the meter reserved"
    );
}

#[derive(Default)]
struct SharedPlainLedger(Mutex<u64>);

#[async_trait]
impl troupekit_core::store::UsageLedger for SharedPlainLedger {
    async fn period_total(&self, _: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(*self.0.lock().unwrap())
    }

    async fn record(&self, _: &str, usage: Usage) -> Result<(), troupekit_core::error::CoreError> {
        *self.0.lock().unwrap() += usage.cost_usd_micros;
        Ok(())
    }
}

#[tokio::test]
async fn two_routes_on_one_ledger_share_one_cloud_cap() {
    let ledger: Arc<dyn troupekit_core::store::UsageLedger> =
        Arc::new(SharedPlainLedger::default());
    let gate_a = Arc::new(Gated::default());
    let gate_b = Arc::new(Gated::default());
    let costly = price(0, 100_000_000_000);
    let build = |cloud: Arc<Gated>| {
        let (local, _) = scripted("local", vec![Step::Reply(0)]);
        RoutedModel::builder(pair_policy(""))
            .on_device("local", local, Price::FREE)
            .remote("cloud", cloud, costly)
            .ledger(ledger.clone())
            .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
            .build()
            .unwrap()
    };
    let leader = build(gate_a.clone());
    let member = build(gate_b.clone());
    let r0 = req();
    let first = leader.complete(&r0);
    let second = async {
        gate_a.entered.notified().await;
        let r = req();
        let out = tokio::time::timeout(std::time::Duration::from_secs(5), member.complete(&r))
            .await
            .expect("second call finished")
            .unwrap();
        gate_a.release.notify_one();
        out
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(text(&first.unwrap()), "cloud");
    assert_eq!(
        text(&second),
        "local",
        "a route sharing the ledger reserved the cap the first route holds"
    );
    assert_eq!(gate_b.calls.load(Ordering::SeqCst), 0);
}

#[derive(Default)]
struct KeyedPlainLedger(Mutex<std::collections::HashMap<String, u64>>);

#[async_trait]
impl troupekit_core::store::UsageLedger for KeyedPlainLedger {
    async fn period_total(&self, key: &str) -> Result<u64, troupekit_core::error::CoreError> {
        Ok(self.0.lock().unwrap().get(key).copied().unwrap_or(0))
    }

    async fn record(
        &self,
        key: &str,
        usage: Usage,
    ) -> Result<(), troupekit_core::error::CoreError> {
        *self.0.lock().unwrap().entry(key.to_string()).or_default() += usage.cost_usd_micros;
        Ok(())
    }
}

#[tokio::test]
async fn a_call_across_midnight_is_recorded_under_the_day_it_was_admitted() {
    const DAY: i64 = 86_400_000;
    let day = 20_800_i64;
    let ledger = Arc::new(KeyedPlainLedger::default());
    let clock = Arc::new(FixedClock::new((day + 1) * DAY - 1_000));
    let cloud = GatedCloud::costing(0);
    let (local, _) = scripted("local", vec![Step::Reply(0)]);
    let model = RoutedModel::builder(pair_policy(""))
        .on_device("local", local, Price::FREE)
        .remote("cloud", cloud.clone(), price(0, 100_000_000_000))
        .ledger(ledger.clone())
        .clock(clock.clone())
        .build()
        .unwrap();
    let r0 = req();
    let first = model.complete(&r0);
    let second = async {
        cloud.entered.notified().await;
        clock.advance(2_000);
        let r = req();
        let out = model.complete(&r).await.unwrap();
        cloud.release.notify_one();
        out
    };
    let (first, second) = tokio::join!(first, second);
    assert_eq!(text(&first.unwrap()), "cloud");
    assert_eq!(text(&second), "cloud");
    let key = |d: i64| format!("route/office/remote/{d}");
    let total = |d: i64| ledger.0.lock().unwrap().get(&key(d)).copied().unwrap_or(0);
    let today = total(day + 1);
    let yesterday = total(day);
    assert_eq!(today, 1_000_000, "today's spend counts only today's call");
    assert_eq!(
        yesterday, 1_000_000,
        "the first call is under its admission day"
    );
}

/// A remote model whose reply reports no usage, so it costs nothing.
struct Unmetered;

#[async_trait]
impl Model for Unmetered {
    fn id(&self) -> &str {
        "cloud"
    }

    async fn complete(&self, _: &CompletionRequest) -> Result<CompletionResponse, ProviderError> {
        let mut reply = answer("cloud", 0);
        reply.usage = Usage::default();
        Ok(reply)
    }

    async fn stream(
        &self,
        req: &CompletionRequest,
        _: &mut (dyn for<'d> FnMut(&'d Delta) + Send),
    ) -> Result<CompletionResponse, ProviderError> {
        self.complete(req).await
    }
}

#[tokio::test]
async fn a_failed_release_after_a_free_reply_is_traced_in_the_call_s_scope() {
    let ledger = Arc::new(StuckRelease::default());
    let cloud = Arc::new(Unmetered);
    let policy = RoutePolicy::parse(
        "r.toml",
        "name = \"r\"\n[[target]]\nid = \"cloud\"\n[budget]\ncloud_usd_per_day = 1.0\n",
    )
    .unwrap();
    let model = RoutedModel::builder(policy)
        .remote("cloud", cloud, price(1, 2))
        .clock(Arc::new(FixedClock::new(1_800_000_000_000)))
        .ledger(ledger.clone())
        .build()
        .unwrap();
    let sink = Arc::new(troupekit_trace::MemorySink::default());
    let tracer = tracer_into(&sink);
    tracer.in_scope(model.complete(&req())).await.unwrap();
    drop(tracer);
    assert_eq!(ledger.releases.load(Ordering::SeqCst), 1);
    let law = traced_records(&sink)
        .into_iter()
        .find(|r| r["name"] == "law.check" && r["fields"]["law"] == "route_hold_released")
        .expect("the failed release after the charge is traced");
    assert_eq!(law["fields"]["reason"], "store");
}

fn planted_target(status: u16) -> Arc<dyn Model> {
    let endpoint = troupekit_providers::model::Endpoint {
        protocol: troupekit_providers::wire::Protocol::OpenAi,
        base_url: format!("https://gw.test/{PLANTED_KEY}/v1"),
        auth: troupekit_providers::wire::AuthStyle::Bearer,
        quirks: Default::default(),
    };
    let reply = troupekit_providers::transport::Scripted::body(status, PLANTED_PROMPT);
    let transport = troupekit_providers::transport::ScriptedTransport::new(vec![reply]);
    let key = troupekit_core::secret::Secret::new(PLANTED_KEY.into()).unwrap();
    let model = troupekit_providers::model::HttpModel::new(
        "vendor/m-1",
        "m-1",
        endpoint,
        Some(key),
        Arc::new(transport),
    );
    Arc::new(model.unwrap())
}

#[tokio::test]
async fn a_route_with_no_answer_says_why_the_last_target_failed() {
    let test = "route::a_route_with_no_answer_says_why_the_last_target_failed";
    if let Some(seen) = traced_and_logged(test) {
        assert_failures(
            &seen,
            "model.http",
            &[("error", "server"), ("error", "auth")],
        );
        assert_failures(&seen, "route.fallback", &[("warn", "server")]);
        assert_failures(&seen, "route.decide", &[("error", "auth")]);
        let ended = seen
            .0
            .iter()
            .find(|r| r["t"] == "end" && r["level"] == "error" && !r["fields"]["plan"].is_null());
        assert_eq!(
            ended.expect("route.decide ends")["fields"]["plan_reason"],
            ""
        );
        return;
    }
    let model = routed(pair_policy(""), planted_target(401), planted_target(500));
    let request = CompletionRequest::user(PLANTED_PROMPT, 16);
    child_tracer()
        .in_scope(model.complete(&request))
        .await
        .unwrap_err();
}
