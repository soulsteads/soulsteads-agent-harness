use soulsteads_harness::error::ProviderFacts;

#[test]
fn downstream_can_construct_provider_facts() {
    let facts = ProviderFacts {
        stage: "request",
        ..Default::default()
    };
    assert_eq!(facts.stage, "request");
}
