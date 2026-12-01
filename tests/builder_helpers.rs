use braintrust_sdk_rust::{
    dataset_insert_builder, feedback_builder, span_log_builder, DatasetInsert,
    DatasetInsertBuilder, Feedback, FeedbackBuilder, SpanLog, SpanLogBuilder,
};

fn span_tags<S: span_log_builder::State>(builder: SpanLogBuilder<S>) -> SpanLogBuilder<S> {
    builder.tag("shared")
}
fn feedback_tags<S: feedback_builder::State>(builder: FeedbackBuilder<S>) -> FeedbackBuilder<S> {
    builder.tag("shared")
}
fn dataset_tags<S: dataset_insert_builder::State>(
    builder: DatasetInsertBuilder<S>,
) -> DatasetInsertBuilder<S> {
    builder.tag("shared")
}

#[test]
fn helpers_accept_configured_builders_without_losing_their_state() {
    let _event = span_tags(SpanLog::builder().input(1)).build();
    let _feedback = feedback_tags(Feedback::builder().comment("useful")).build();
    let record = dataset_tags(DatasetInsert::builder().input(1)).build();
    assert_eq!(record.input(), &serde_json::json!(1));
    assert_eq!(record.tags().unwrap(), &["shared"]);
}
