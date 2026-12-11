use troupekit_core::event::Usage;
use troupekit_providers::catalog::{CacheWritePrice, Catalog, CatalogError, ModelSpec, Price};
use troupekit_providers::wire::{AuthStyle, MaxTokensField, Protocol, SchemaMode};

const CATALOG: &str = troupekit_providers::BUILTIN_CATALOG;

fn usage(input_tokens: u64, output_tokens: u64) -> Usage {
    Usage {
        input_tokens,
        output_tokens,
        cost_usd_micros: 0,
        ..Default::default()
    }
}

fn vendor(extra: &str) -> String {
    format!(
        "[[vendor]]\nid = \"v\"\nname = \"V\"\nprotocol = \"openai_compatible\"\nbase_url = \"https://v.test/v1\"\nauth = \"bearer\"\n{extra}\n"
    )
}

#[test]
fn shipped_catalog_loads_with_every_required_vendor() {
    let c = Catalog::load(CATALOG).unwrap();
    let ids: Vec<&str> = c.vendors().iter().map(|v| v.id.as_str()).collect();
    for want in [
        "anthropic",
        "openai",
        "google",
        "openrouter",
        "groq",
        "deepseek",
        "mistral",
        "ollama",
        "lmstudio",
    ] {
        assert!(ids.contains(&want), "{want}");
    }
    let anthropic = c.vendor("anthropic").unwrap();
    assert_eq!(
        (
            anthropic.protocol,
            anthropic.auth,
            anthropic.quirks.temperature
        ),
        (Protocol::Anthropic, AuthStyle::XApiKey, false)
    );
    for m in [
        "anthropic/claude-opus-5-5",
        "anthropic/claude-sonnet-5-5",
        "anthropic/claude-haiku-5-5",
        "openai/gpt-6.2-sol",
        "openai/gpt-6.1-terra",
        "openai/gpt-6-luna",
        "google/gemini-3.8-flash",
        "google/gemini-3.5-flash-lite",
        "google/gemini-3.1-pro-preview",
    ] {
        let price = c.price(m).unwrap();
        assert!(
            price.verified && price.output_usd_micros_per_mtok > 0,
            "{m}"
        );
    }
    for (id, source) in [
        (
            "anthropic",
            "https://platform.claude.com/docs/en/about-claude/pricing",
        ),
        ("openai", "https://developers.openai.com/api/docs/pricing"),
        ("google", "https://ai.google.dev/gemini-api/docs/pricing"),
    ] {
        assert_eq!(
            c.vendor(id).unwrap().price_source.as_deref(),
            Some(source),
            "{id}"
        );
    }
    assert_eq!(
        c.price("openai/gpt-6.2-sol")
            .unwrap()
            .cost_usd_micros(&usage(272_001, 1_000_000)),
        1_088_004 + 15_000_000
    );
    assert_eq!(
        c.price("google/gemini-3.1-pro-preview")
            .unwrap()
            .cost_usd_micros(&usage(200_000, 1_000_000)),
        400_000 + 12_000_000
    );
    assert_eq!(
        c.vendor("openai").unwrap().quirks.max_tokens_field,
        MaxTokensField::MaxCompletionTokens
    );
    assert!(c.vendor("openai").unwrap().quirks.prompt_cache_key);
    assert!(
        !c.vendor("deepseek").unwrap().quirks.prompt_cache_key,
        "only OpenAI gets the key"
    );
    assert_eq!(c.vendor("google").unwrap().protocol, Protocol::Gemini);
    assert_eq!(
        c.vendor("deepseek").unwrap().quirks.output_schema,
        SchemaMode::Unsupported
    );
    for local in ["ollama", "lmstudio"] {
        let v = c.vendor(local).unwrap();
        assert!(v.open_models && v.auth == AuthStyle::NoKey, "{local}");
    }
    for v in c.vendors() {
        for m in &v.models {
            if !m.price_verified {
                assert_eq!(
                    (m.input_usd_micros_per_mtok, m.output_usd_micros_per_mtok),
                    (0, 0),
                    "{}/{}",
                    v.id,
                    m.id
                );
            }
            assert!(m.context_window > 0, "{}/{}", v.id, m.id);
        }
    }
}

#[test]
fn prices_round_up_and_switch_to_long_context_rates() {
    let c = Catalog::load(CATALOG).unwrap();
    let opus = c.price("anthropic/claude-opus-5-5").unwrap();
    assert_eq!(
        opus.cost_usd_micros(&usage(1_000_000, 1_000_000)),
        24_000_000
    );
    assert_eq!(opus.cost_usd_micros(&usage(1, 0)), 4);
    let haiku = c.price("anthropic/claude-haiku-5-5").unwrap();
    assert_eq!(haiku.cost_usd_micros(&usage(100_000, 0)), 10_000);
    assert_eq!(haiku.cost_usd_micros(&usage(100_001, 0)), 50_001);
    assert_eq!(haiku.cost_usd_micros(&usage(1, 1)), 1);
    assert_eq!(Price::FREE.cost_usd_micros(&usage(u64::MAX, u64::MAX)), 0);
    let max = Price {
        input_usd_micros_per_mtok: u64::MAX,
        output_usd_micros_per_mtok: u64::MAX,
        verified: true,
        long_context: None,
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: None,
        cache_write_usd_micros_per_mtok: None,
    };
    assert_eq!(max.cost_usd_micros(&usage(u64::MAX, u64::MAX)), u64::MAX);
}

#[test]
fn hosted_searches_are_priced_per_search() {
    use serde_json::json;
    use troupekit_core::message::{ContentPart, Message, Role};
    use troupekit_providers::request::{CompletionResponse, StopReason};
    let c = Catalog::load(CATALOG).unwrap();
    let opus = c.price("anthropic/claude-opus-5-5").unwrap();
    assert_eq!(opus.search_usd_micros, 10_000);
    assert_eq!(c.price("openai/gpt-6.2-sol").unwrap().search_usd_micros, 0);
    let call = ContentPart::Hosted {
        tool: Some("web_search".into()),
        block: json!({"type": "server_tool_use"}),
    };
    let fetch = ContentPart::Hosted {
        tool: Some("web_fetch".into()),
        block: json!({"type": "server_tool_use"}),
    };
    let reply = CompletionResponse {
        message: Message::new(Role::Assistant, vec![call.clone(), call, fetch]).unwrap(),
        usage: usage(1_000_000, 0),
        stop: StopReason::EndTurn,
    };
    assert_eq!(opus.reply_cost_usd_micros(&reply), 4_000_000 + 2 * 10_000);
}

#[test]
fn resolves_selectors() {
    let c = Catalog::load(CATALOG).unwrap();
    assert!(c.price("openrouter/anthropic/claude-opus-5.5").is_ok());
    assert_eq!(c.price("ollama/qwen3:8b").unwrap(), Price::FREE);
    assert!(matches!(
        c.price("anthropic"),
        Err(CatalogError::BadSelector(_))
    ));
    assert!(matches!(c.price("/x"), Err(CatalogError::BadSelector(_))));
    assert!(matches!(
        c.price("nobody/x"),
        Err(CatalogError::UnknownVendor(_))
    ));
    assert!(matches!(
        c.price("anthropic/claude-nope"),
        Err(CatalogError::UnknownModel(_))
    ));
    assert!(matches!(
        c.price("ollama/bad id"),
        Err(CatalogError::BadSelector(_))
    ));
}

#[test]
fn rejects_bad_catalogs() {
    let model = "[[vendor.model]]\nid = \"m\"\ncontext_window = 1\ninput_usd_micros_per_mtok = 0\noutput_usd_micros_per_mtok = 0\nprice_verified = false\n";
    assert!(Catalog::load(&vendor(model)).is_ok());
    let paid = model
        .replace(
            "output_usd_micros_per_mtok = 0",
            "output_usd_micros_per_mtok = 5",
        )
        .replace("price_verified = false", "price_verified = true");
    assert!(
        Catalog::load(&vendor(&format!(
            "price_source = \"https://v.test/prices\"\n{paid}"
        )))
        .is_ok()
    );
    let parse = [
        "vendor = = 1".to_string(),
        vendor("color = \"red\""),
        vendor("quirks = { typo = true }"),
        vendor("protocol2 = 1"),
    ];
    for text in parse {
        assert!(
            matches!(Catalog::load(&text), Err(CatalogError::Parse(_))),
            "{text}"
        );
    }
    let invalid = [
        format!("{}{}", vendor(""), vendor("")),
        vendor("").replace("id = \"v\"", "id = \"Bad Id\""),
        vendor("").replace("name = \"V\"", "name = \" \""),
        vendor("").replace("https://v.test/v1", "http://v.test/v1"),
        vendor("").replace("https://v.test/v1", "ftp://v.test"),
        vendor(&model.replace("id = \"m\"", "id = \"a b\"")),
        vendor(&format!("{model}{model}")),
        vendor(&format!(
            "{model}long_context = {{ above_input_tokens = 0, input_usd_micros_per_mtok = 1, output_usd_micros_per_mtok = 1 }}\n"
        )),
        vendor(&paid),
        vendor(&format!("price_source = \"http://v.test/prices\"\n{paid}")),
    ];
    for text in invalid {
        assert!(
            matches!(Catalog::load(&text), Err(CatalogError::Invalid(_))),
            "{text}"
        );
    }
    let keyless_http = vendor("")
        .replace("https://v.test/v1", "http://localhost:9/v1")
        .replace("auth = \"bearer\"", "auth = \"none\"");
    assert!(Catalog::load(&keyless_http).is_ok());
}

fn embedding(vendor_id: &str, extra: &str) -> String {
    format!(
        "[[embedding]]\nvendor = \"{vendor_id}\"\nid = \"e\"\ndims = 8\ninput_usd_micros_per_mtok = 0\nprice_verified = false\n{extra}\n"
    )
}

#[test]
fn catalog_without_embeddings_still_loads() {
    let c = Catalog::load(&vendor("")).unwrap();
    assert!(c.embedding_specs().is_empty());
    assert_eq!(Catalog::load(&toml::to_string(&c).unwrap()).unwrap(), c);
}

#[test]
fn embedding_rows_parse_and_list() {
    let text = format!(
        "{}{}{}",
        vendor(""),
        embedding("v", "max_batch = 16"),
        embedding("v", "").replace("id = \"e\"", "id = \"f\"")
    );
    let c = Catalog::load(&text).unwrap();
    let specs = c.embedding_specs();
    assert_eq!(specs.len(), 2);
    assert_eq!(
        (
            specs[0].vendor.as_str(),
            specs[0].id.as_str(),
            specs[0].dims,
            specs[0].max_batch
        ),
        ("v", "e", 8, 16)
    );
    assert_eq!(specs[1].max_batch, 64);
    assert!(!specs[1].price_verified);
    let invalid = [
        format!(
            "{}{}",
            vendor(""),
            embedding("v", "").replace("dims = 8", "dims = 0")
        ),
        format!(
            "{}{}",
            vendor(""),
            embedding("v", "").replace("dims = 8", "dims = 65537")
        ),
        format!("{}{}", vendor(""), embedding("v", "max_batch = 0")),
        format!("{}{}", vendor(""), embedding("v", "max_batch = 2049")),
        format!(
            "{}{}",
            vendor(""),
            embedding("v", "").replace("id = \"e\"", "id = \"a b\"")
        ),
        format!("{}{}{}", vendor(""), embedding("v", ""), embedding("v", "")),
        format!(
            "{}{}",
            vendor(""),
            embedding("v", "").replace(
                "input_usd_micros_per_mtok = 0\nprice_verified = false",
                "input_usd_micros_per_mtok = 5\nprice_verified = true"
            )
        ),
        format!(
            "{}{}",
            vendor("").replace(
                "protocol = \"openai_compatible\"",
                "protocol = \"anthropic\""
            ),
            embedding("v", "")
        ),
    ];
    for text in invalid {
        assert!(
            matches!(Catalog::load(&text), Err(CatalogError::Invalid(_))),
            "{text}"
        );
    }
    assert!(matches!(
        Catalog::load(&format!("{}{}", vendor(""), embedding("v", "colour = 1"))),
        Err(CatalogError::Parse(_))
    ));
}

#[test]
fn embedding_for_unknown_vendor_is_refused() {
    let text = format!("{}{}", vendor(""), embedding("nobody", ""));
    assert_eq!(
        Catalog::load(&text),
        Err(CatalogError::UnknownVendor("nobody".into()))
    );
}

#[test]
fn shipped_catalog_embeddings_name_known_vendors() {
    let c = Catalog::load(CATALOG).unwrap();
    assert!(!c.embedding_specs().is_empty());
    for e in c.embedding_specs() {
        let v = c
            .vendor(&e.vendor)
            .expect("embedding vendor is in the catalog");
        assert!(
            matches!(
                v.protocol,
                Protocol::OpenAi | Protocol::OpenAiCompatible | Protocol::Gemini
            ),
            "{}",
            e.id
        );
        assert!(e.dims > 0 && e.max_batch > 0);
    }
    let small = c
        .embedding_specs()
        .iter()
        .find(|e| e.id == "text-embedding-3-small")
        .unwrap();
    assert_eq!(
        (
            small.dims,
            small.input_usd_micros_per_mtok,
            small.price_verified
        ),
        (1536, 20_000, true)
    );
}

#[test]
fn vendors_that_bill_cache_writes_price_them_on_every_model() {
    let c = Catalog::load(CATALOG).unwrap();
    for vendor in ["anthropic", "openai"] {
        for m in &c.vendor(vendor).unwrap().models {
            assert!(m.cache_read_usd_micros_per_mtok.is_some(), "{} read", m.id);
            assert!(
                m.cache_write_usd_micros_per_mtok.is_some(),
                "{} write",
                m.id
            );
            if let Some(lc) = m.long_context {
                assert!(
                    lc.cache_read_usd_micros_per_mtok.is_some(),
                    "{} long read",
                    m.id
                );
                assert!(
                    lc.cache_write_usd_micros_per_mtok.is_some(),
                    "{} long write",
                    m.id
                );
            }
        }
    }
}

#[test]
fn cache_tokens_are_charged_at_the_catalog_cache_prices() {
    let c = Catalog::load(CATALOG).unwrap();
    let opus = c
        .vendor("anthropic")
        .unwrap()
        .models
        .iter()
        .find(|m| m.id == "claude-opus-5-5")
        .unwrap()
        .price();
    let call = Usage {
        input_tokens: 3_000_000,
        cache_read_tokens: 1_000_000,
        cache_write_tokens: 1_000_000,
        ..Default::default()
    };
    assert_eq!(opus.cost_usd_micros(&call), 4_000_000 + 200_000 + 5_000_000);
    let haiku = c
        .vendor("anthropic")
        .unwrap()
        .models
        .iter()
        .find(|m| m.id == "claude-haiku-5-5")
        .unwrap()
        .price();
    let long = Usage {
        input_tokens: 300_000,
        cache_read_tokens: 100_000,
        cache_write_tokens: 100_000,
        ..Default::default()
    };
    assert_eq!(
        haiku.cost_usd_micros(&long),
        50_000 + 5_000 + 62_500,
        "long-context cache rates above 100K"
    );
}

#[test]
fn cache_counts_above_the_input_never_charge_twice() {
    let p = Price {
        cache_read_usd_micros_per_mtok: Some(0),
        cache_write_usd_micros_per_mtok: Some(0.into()),
        ..Price {
            input_usd_micros_per_mtok: 1_000_000,
            ..Price::FREE
        }
    };
    let odd = Usage {
        input_tokens: 10,
        cache_read_tokens: 40,
        cache_write_tokens: 40,
        ..Default::default()
    };
    assert_eq!(
        p.cost_usd_micros(&odd),
        0,
        "all 10 input tokens were cache reads"
    );
}

fn catalog_price(selector: &str) -> Price {
    Catalog::load(CATALOG).unwrap().price(selector).unwrap()
}

fn docs_example_usage() -> Usage {
    Usage {
        input_tokens: 12_000,
        cache_read_tokens: 4_000,
        cache_write_tokens: 7_000,
        cache_write_1h_tokens: 4_000,
        ..Default::default()
    }
}

#[test]
fn twelve_hour_writes_follow_the_documented_openai_example() {
    let toml = vendor(
        "price_source = \"https://v.test/prices\"\n[[vendor.model]]\nid = \"m\"\ncontext_window = 1000000\ninput_usd_micros_per_mtok = 1000000\noutput_usd_micros_per_mtok = 4000000\nprice_verified = true\ncache_read_usd_micros_per_mtok = 100000\ncache_write_usd_micros_per_mtok = 1250000\ncache_write_long_input_permille = 2500",
    );
    let price = Catalog::load(&toml).unwrap().price("v/m").unwrap();
    assert_eq!(price.cost_usd_micros(&docs_example_usage()), 15_150);
}

#[test]
fn sol_bills_twelve_hour_writes_at_five_dollars_per_million() {
    let sol = catalog_price("openai/gpt-6.2-sol");
    let usage = Usage {
        output_tokens: 500,
        ..docs_example_usage()
    };
    assert_eq!(sol.cost_usd_micros(&usage), 34_900);
}

#[test]
fn terra_bills_twelve_hour_writes_at_two_fifty_per_million() {
    let terra = catalog_price("openai/gpt-6.1-terra");
    assert_eq!(terra.cost_usd_micros(&docs_example_usage()), 14_950);
}

#[test]
fn twelve_hour_writes_double_with_the_long_context_input() {
    let sol = catalog_price("openai/gpt-6.2-sol");
    let call = Usage {
        input_tokens: 300_000,
        cache_read_tokens: 100_000,
        cache_write_tokens: 100_000,
        cache_write_1h_tokens: 40_000,
        ..Default::default()
    };
    assert_eq!(sol.cost_usd_micros(&call), 1_120_000);
}

#[test]
fn twelve_hour_writes_raise_the_pre_flight_bound_for_responses_models() {
    let sol = catalog_price("openai/gpt-6.2-sol");
    let usage = Usage {
        input_tokens: 1_000_000,
        ..Default::default()
    };
    assert_eq!(sol.worst_case_cost_usd_micros(&usage), 10_000_000);
}

#[test]
fn anthropic_one_hour_writes_stay_at_twice_the_input() {
    let opus = catalog_price("anthropic/claude-opus-5-5");
    let call = Usage {
        input_tokens: 3_000_000,
        cache_read_tokens: 1_000_000,
        cache_write_tokens: 1_000_000,
        cache_write_1h_tokens: 400_000,
        ..Default::default()
    };
    assert_eq!(opus.cost_usd_micros(&call), 10_400_000);
    let all = Usage {
        input_tokens: 1_000_000,
        ..Default::default()
    };
    assert_eq!(opus.worst_case_cost_usd_micros(&all), 8_000_000);
}

fn long_write_model(permille: u64) -> String {
    vendor(&format!(
        "price_source = \"https://v.test/prices\"\n[[vendor.model]]\nid = \"m\"\ncontext_window = 1000000\ninput_usd_micros_per_mtok = 1000000\noutput_usd_micros_per_mtok = 4000000\nprice_verified = true\ncache_write_usd_micros_per_mtok = 1250000\ncache_write_long_input_permille = {permille}"
    ))
}

#[test]
fn a_long_write_rate_below_the_input_rate_is_refused() {
    for permille in [0, 1, 999] {
        let err = Catalog::load(&long_write_model(permille)).unwrap_err();
        assert!(
            err.to_string().contains("cache_write_long_input_permille"),
            "{permille}: {err}"
        );
    }
    let price = Catalog::load(&long_write_model(1000))
        .unwrap()
        .price("v/m")
        .unwrap();
    let usage = Usage {
        input_tokens: 1000,
        cache_write_tokens: 1000,
        cache_write_1h_tokens: 1000,
        ..Default::default()
    };
    assert_eq!(price.cost_usd_micros(&usage), 1250);
}

#[test]
fn the_cache_write_price_reads_a_bare_integer_and_a_tiered_table() {
    let bare: CacheWritePrice = serde_json::from_str("1250000").unwrap();
    assert_eq!(bare.usd_micros_per_mtok, 1_250_000);
    assert_eq!(serde_json::to_string(&bare).unwrap(), "1250000");
    let tiered: CacheWritePrice =
        serde_json::from_str(r#"{"usd_micros_per_mtok":1250000,"long_input_permille":2500}"#)
            .unwrap();
    assert_eq!(tiered.usd_micros_per_mtok, 1_250_000);
    let text = serde_json::to_string(&tiered).unwrap();
    assert_eq!(
        serde_json::from_str::<CacheWritePrice>(&text).unwrap(),
        tiered
    );
    assert!(text.contains("2500"), "{text}");
}

#[test]
fn the_cache_write_price_refuses_a_long_rate_below_the_input_rate() {
    for permille in [0, 999] {
        let text = format!(r#"{{"usd_micros_per_mtok":1250000,"long_input_permille":{permille}}}"#);
        assert!(
            serde_json::from_str::<CacheWritePrice>(&text).is_err(),
            "{permille}"
        );
    }
}

#[test]
fn a_model_row_with_a_long_write_rate_below_the_input_rate_does_not_deserialize() {
    for permille in [0, 999] {
        let text = format!(
            "id = \"m\"\ncontext_window = 1000\ninput_usd_micros_per_mtok = 1\noutput_usd_micros_per_mtok = 1\nprice_verified = true\ncache_write_usd_micros_per_mtok = 1\ncache_write_long_input_permille = {permille}"
        );
        assert!(toml::from_str::<ModelSpec>(&text).is_err(), "{permille}");
    }
}

#[test]
fn a_long_cache_write_never_bills_below_the_short_write_rate() {
    let price = Price {
        input_usd_micros_per_mtok: 1_000_000,
        output_usd_micros_per_mtok: 1_000_000,
        verified: true,
        long_context: None,
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: None,
        cache_write_usd_micros_per_mtok: Some(CacheWritePrice::from(3_000_000)),
    };
    let long = Usage {
        input_tokens: 1_000_000,
        cache_write_tokens: 1_000_000,
        cache_write_1h_tokens: 1_000_000,
        ..Default::default()
    };
    let short = Usage {
        cache_write_1h_tokens: 0,
        ..long
    };
    assert_eq!(price.cost_usd_micros(&short), 3_000_000);
    assert_eq!(price.cost_usd_micros(&long), 3_000_000);
    assert_eq!(price.rates(1_000_000).cache_write_long, 3_000_000);
}

fn priced(fields: &str, long_context: &str) -> String {
    vendor(&format!(
        "[[vendor.model]]\nid = \"m\"\ncontext_window = 1000000\ninput_usd_micros_per_mtok = 1000\noutput_usd_micros_per_mtok = 2000\nprice_verified = false\n{fields}\n{long_context}\n"
    ))
}

fn long(fields: &str) -> String {
    format!(
        "long_context = {{ above_input_tokens = 800, input_usd_micros_per_mtok = 1500, output_usd_micros_per_mtok = 3000{fields} }}"
    )
}

#[test]
fn a_price_order_the_billing_code_cannot_bound_is_refused() {
    let refused = [
        priced("cache_read_usd_micros_per_mtok = 1001", ""),
        priced("cache_write_usd_micros_per_mtok = 999", ""),
        priced("", &long(", cache_read_usd_micros_per_mtok = 1501")),
        priced("", &long(", cache_write_usd_micros_per_mtok = 1499")),
        priced(
            "",
            &long("").replace(
                "input_usd_micros_per_mtok = 1500",
                "input_usd_micros_per_mtok = 999",
            ),
        ),
        priced(
            "",
            &long("").replace(
                "output_usd_micros_per_mtok = 3000",
                "output_usd_micros_per_mtok = 1999",
            ),
        ),
        priced(
            "cache_read_usd_micros_per_mtok = 500",
            &long(", cache_read_usd_micros_per_mtok = 499"),
        ),
        priced(
            "cache_write_usd_micros_per_mtok = 4000",
            &long(", cache_write_usd_micros_per_mtok = 3999"),
        ),
        priced("cache_write_usd_micros_per_mtok = 4000", &long("")),
    ];
    for text in refused {
        assert!(
            matches!(Catalog::load(&text), Err(CatalogError::Invalid(_))),
            "{text}"
        );
    }
}

#[test]
fn an_ordered_price_is_accepted_at_every_boundary() {
    let accepted = [
        priced("", ""),
        priced(
            "cache_read_usd_micros_per_mtok = 1000\ncache_write_usd_micros_per_mtok = 1000",
            &long(
                ", cache_read_usd_micros_per_mtok = 1500, cache_write_usd_micros_per_mtok = 1500",
            ),
        ),
        priced(
            "cache_read_usd_micros_per_mtok = 100\ncache_write_usd_micros_per_mtok = 4000\ncache_write_long_input_permille = 2500",
            &long(", cache_read_usd_micros_per_mtok = 100, cache_write_usd_micros_per_mtok = 4000"),
        ),
    ];
    for text in accepted {
        assert!(Catalog::load(&text).is_ok(), "{text}");
    }
}

fn disordered() -> Price {
    Price {
        input_usd_micros_per_mtok: 1000,
        output_usd_micros_per_mtok: 2000,
        verified: true,
        long_context: Some(troupekit_providers::catalog::LongContextPrice {
            above_input_tokens: 800,
            input_usd_micros_per_mtok: 900,
            output_usd_micros_per_mtok: 1500,
            cache_read_usd_micros_per_mtok: Some(950),
            cache_write_usd_micros_per_mtok: Some(100),
        }),
        search_usd_micros: 0,
        cache_read_usd_micros_per_mtok: Some(5000),
        cache_write_usd_micros_per_mtok: Some(CacheWritePrice::from(10)),
    }
}

#[test]
fn check_order_names_the_first_break_and_accepts_an_ordered_price() {
    assert!(Price::FREE.check_order().is_ok());
    let err = disordered().check_order().unwrap_err();
    assert!(err.to_string().contains("cache read"), "{err}");
}

#[test]
fn a_disordered_hand_built_price_never_bills_below_the_ordered_bound() {
    let price = disordered();
    let plain = |input_tokens| usage(input_tokens, 10);
    let read = |input_tokens| Usage {
        cache_read_tokens: input_tokens,
        ..plain(input_tokens)
    };
    let write = |input_tokens| Usage {
        cache_write_tokens: input_tokens,
        cache_write_1h_tokens: input_tokens,
        ..plain(input_tokens)
    };
    for n in [100, 800, 801, 5000] {
        let base = price.cost_usd_micros(&plain(n));
        assert!(price.cost_usd_micros(&read(n)) <= base, "read at {n}");
        assert!(price.cost_usd_micros(&write(n)) >= base, "write at {n}");
    }
    let low = price.cost_usd_micros(&plain(800));
    assert!(price.cost_usd_micros(&plain(801)) >= low, "long context");
    let (b, h) = (price.rates(0), price.rates(801));
    assert!(h.input >= b.input && h.output >= b.output);
    assert!(h.cache_read >= b.cache_read && h.cache_write >= b.cache_write);
    assert!(h.cache_write_long >= b.cache_write_long);
}

#[test]
fn deserializing_a_catalog_applies_the_same_checks_as_load() {
    let text = priced("cache_read_usd_micros_per_mtok = 1001", "");
    let err = toml::from_str::<Catalog>(&text).unwrap_err();
    assert!(err.to_string().contains("cache read"), "{err}");
    assert!(toml::from_str::<Catalog>(&priced("", "")).is_ok());
}

#[test]
fn a_cache_read_above_input_bills_at_least_its_stated_read_cost() {
    let price = Price {
        input_usd_micros_per_mtok: 1_000_000,
        cache_read_usd_micros_per_mtok: Some(2_000_000),
        ..Price::FREE
    };
    let u = Usage {
        input_tokens: 1_000_000,
        cache_read_tokens: 1_000_000,
        ..Usage::default()
    };
    assert!(price.cost_usd_micros(&u) >= 2_000_000);
}

#[test]
fn normalising_a_price_never_lowers_a_stated_rate() {
    let grid = [0u64, 1, 500, 1000, 2000, 5000];
    for &input in &grid {
        for &read in &grid {
            for &write in &grid {
                for &lc in &grid {
                    let price = Price {
                        input_usd_micros_per_mtok: input,
                        output_usd_micros_per_mtok: 7,
                        cache_read_usd_micros_per_mtok: Some(read),
                        cache_write_usd_micros_per_mtok: Some(CacheWritePrice::from(write)),
                        long_context: Some(troupekit_providers::catalog::LongContextPrice {
                            above_input_tokens: 100,
                            input_usd_micros_per_mtok: lc,
                            output_usd_micros_per_mtok: 7,
                            cache_read_usd_micros_per_mtok: Some(lc),
                            cache_write_usd_micros_per_mtok: Some(lc),
                        }),
                        ..Price::FREE
                    };
                    let base = price.rates(0);
                    let high = price.rates(101);
                    let ctx = format!("{input} {read} {write} {lc}");
                    assert!(base.input >= input && base.input >= read, "{ctx}");
                    assert!(base.cache_read >= read, "{ctx}");
                    assert!(base.cache_write >= write, "{ctx}");
                    assert!(base.cache_read <= base.input, "{ctx}");
                    assert!(high.input >= lc && high.cache_read >= lc, "{ctx}");
                    assert!(high.cache_write >= lc, "{ctx}");
                    assert!(high.input >= base.input, "{ctx}");
                }
            }
        }
    }
}
