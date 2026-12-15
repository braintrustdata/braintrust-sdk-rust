use braintrust_sdk_rust::eval::*;
use braintrust_sdk_rust::*;

fn main() -> anyhow::Result<()> {
    // The shared SDK runtime drives work; this thread waits for results.
    let client = BraintrustClient::builder().build().blocking_wait()?;

    // Define test cases
    let cases = vec![
        Case::builder()
            .input("hello".to_string())
            .expected("HELLO".to_string())
            .build(),
        Case::builder()
            .input("world".to_string())
            .expected("WORLD".to_string())
            .build(),
        Case::builder()
            .input("sync".to_string())
            .expected("SYNC".to_string())
            .build(),
    ];

    // Define a simple sync task: uppercase the input
    let task = SyncFnTask::new(|input: &String, _hooks| Ok(input.to_uppercase()));

    // Define scorers (they work in both sync and async contexts)
    let scorers: Vec<Box<dyn Scorer<String, String>>> = vec![
        Box::new(ExactMatch::new()),
        // Return `None` to skip a case; `Some(value)` is named after the scorer.
        Box::new(SyncFnScorer::new(
            "short_input",
            |args: ScorerArgs<'_, String, String>| {
                let length = args.input().len();
                Ok((length > 0).then_some(if length <= 5 { 1.0 } else { 0.0 }))
            },
        )),
    ];

    // Run evaluation synchronously
    println!("Starting synchronous evaluation...\n");

    let definition = EvalDefinition::new(Box::new(task), scorers)?;
    let result = client
        .eval(
            EvalOpts::builder()
                .name("sync-uppercase-eval".to_string())
                .source(cases.into())
                .definition(definition)
                .build(),
        )
        .blocking_wait()?;

    // Print results
    println!("\n=== Results ===\n");
    println!("Total cases: {}", result.total_cases());
    println!("Successful: {}", result.successful_cases());
    println!("Failed: {}", result.failed_cases());

    println!("\n=== Score Statistics ===\n");
    for stat in result.score_stats() {
        println!(
            "{}: mean={:.3}, min={:.3}, max={:.3}",
            stat.name(),
            stat.mean(),
            stat.min(),
            stat.max()
        );
    }

    Ok(())
}
