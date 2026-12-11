use braintrust_sdk_rust::eval::*;

#[test]
fn test_case_default() {
    let case: Case<String, String> = Case::builder().input("hello".to_string()).build();

    assert_eq!(case.input(), "hello");
    assert_eq!(case.expected(), None);
    assert_eq!(case.metadata(), None);
    assert_eq!(case.tags(), None);
}

#[tokio::test]
async fn test_scorers() {
    // Test built-in scorers work correctly

    // ExactMatch
    let scorer = ExactMatch::new();
    let expected = String::from("TEST");
    let input = "test".to_string();
    let output = "TEST".to_string();
    let args = ScorerArgs::builder()
        .input(&input)
        .output(&output)
        .expected(&expected)
        .build();
    let scores = scorer.score(args).await.unwrap();
    assert_eq!(scores[0].score(), Some(1.0));

    // Levenshtein
    let scorer = LevenshteinScorer::new();
    let expected = String::from("hallo");
    let input = "test".to_string();
    let output = "hello".to_string();
    let args = ScorerArgs::builder()
        .input(&input)
        .output(&output)
        .expected(&expected)
        .build();
    let scores = scorer.score(args).await.unwrap();
    assert!(scores[0].score().unwrap() > 0.7); // ~0.8 similarity

    // NumericDiff
    let scorer = NumericDiffScorer::new();
    let input = "test".to_string();
    let output = 10.0;
    let args = ScorerArgs::builder()
        .input(&input)
        .output(&output)
        .expected(&8.0)
        .build();
    let scores = scorer.score(args).await.unwrap();
    // |10 - 8| / (10 + 8) away from a perfect match.
    assert!((scores[0].score().unwrap() - 8.0 / 9.0).abs() < 1e-9);
}
