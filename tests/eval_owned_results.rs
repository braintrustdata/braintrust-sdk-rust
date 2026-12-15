use braintrust_sdk_rust::eval::*;

#[test]
fn partial_results_release_nonclone_outputs_to_the_caller() {
    struct Output(Box<usize>);
    let source = CaseSource::from_results(vec![
        Ok(Case::builder().input(3).build()),
        Err(anyhow::anyhow!("source unavailable")),
    ]);
    let definition = EvalDefinition::new(
        Box::new(SimpleFnTask::new(|input: &usize| {
            Ok(Output(Box::new(input * 2)))
        })),
        vec![Box::new(scorer("unscored", |_args| {
            Box::pin(async { Ok(vec![]) })
        }))],
    )
    .unwrap();
    let error = match run(EvalOpts::builder()
        .name("owned".into())
        .source(source)
        .definition(definition)
        .max_concurrency(1)
        .quiet(true)
        .build())
    .blocking_wait()
    {
        Err(braintrust_sdk_rust::BlockingWaitError::Operation(error)) => error,
        _ => panic!("source must fail after the first completed case"),
    };
    assert!(matches!(
        error.failures(),
        [EvalRunFailure::Source { case_index: 1, .. }]
    ));
    let mut results = error.into_partial().unwrap().into_results().into_iter();
    let output = results.next().unwrap().into_output().unwrap();
    assert_eq!(*output.0, 6);
    assert!(results.next().is_none());
}
