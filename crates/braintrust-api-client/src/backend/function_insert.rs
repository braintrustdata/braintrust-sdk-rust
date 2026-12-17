//! Request models for the SDK bundle upload endpoint.
use crate::types;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

/// A batch of function definitions saved together.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct BundleInsertRequest {
    pub functions: Vec<BundleFunction>,
}

impl BundleInsertRequest {
    pub fn new(functions: Vec<BundleFunction>) -> Self {
        Self { functions }
    }
}

/// The insert-time form of a function, before the backend resolves bundle references.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct BundleFunction {
    pub name: String,
    pub slug: String,
    pub project_id: uuid::Uuid,
    pub function_data: BundleFunctionData,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub description: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub function_schema: Option<Option<types::CreateFunctionFunctionSchema>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub function_type: Option<Option<types::FunctionTypeEnumNullish>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub origin: Option<Option<types::CreateFunctionOrigin>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub prompt_data: Option<Option<BundlePromptData>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub tags: Option<Option<Vec<String>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub metadata: Option<Option<Map<String, Value>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub environments: Option<Option<Vec<BundleEnvironment>>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub topic_map_bundle: Option<Option<String>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub topic_map_report: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub if_exists: Option<BundleIfExists>,
}

impl BundleFunction {
    pub fn new(
        name: String,
        slug: String,
        project_id: uuid::Uuid,
        function_data: BundleFunctionData,
    ) -> Self {
        Self {
            name,
            slug,
            project_id,
            function_data,
            description: None,
            function_schema: None,
            function_type: None,
            origin: None,
            prompt_data: None,
            tags: None,
            metadata: None,
            environments: None,
            topic_map_bundle: None,
            topic_map_report: None,
            if_exists: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct BundleEnvironment {
    pub slug: String,
}

impl BundleEnvironment {
    pub fn new(slug: String) -> Self {
        Self { slug }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum BundleIfExists {
    Error,
    Ignore,
    Replace,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct BundlePromptData {
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub mcp: Option<Option<types::PromptDataNullishMcp>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub options: Option<Option<types::PromptOptionsNullish>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub origin: Option<Option<types::PromptDataNullishOrigin>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub parser: Option<Option<types::PromptParserNullish>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub preprocessor: Option<Option<types::PreprocessorId>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub prompt: Option<Option<types::PromptBlockDataNullish>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub template_format: Option<Option<types::PromptDataNullishTemplateFormat>>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "present"
    )]
    pub tool_functions: Option<Option<Vec<BundleToolReference>>>,
}

/// A saved tool or a tool identified by its slug in the same insert request.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum BundleToolReference {
    Saved(types::PromptDataNullishToolFunctionsItem),
    Bundle(BundleTool),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum BundleTool {
    Slug { project_id: String, slug: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum BundleFunctionData {
    Function(types::FunctionData),
    TopicMap(BundleTopicMap),
}

/// The source facet can be resolved by the backend during insertion.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[non_exhaustive]
pub enum BundleTopicMap {
    TopicMap {
        embedding_model: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        automation_btql_filter: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        btql_filter: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        bundle_key: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        disable_reconciliation: Option<bool>,
        #[serde(skip_serializing_if = "Option::is_none")]
        distance_threshold: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        generation_settings: Option<types::TopicMapGenerationSettings>,
        #[serde(skip_serializing_if = "Option::is_none")]
        reconcile_mode: Option<types::TopicMapDataReconcileMode>,
        #[serde(skip_serializing_if = "Option::is_none")]
        report_key: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_facet: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source_facet_function: Option<types::TopicMapDataSourceFacetFunction>,
        #[serde(skip_serializing_if = "Option::is_none")]
        topic_names: Option<types::TopicMapDataTopicNames>,
    },
}

// Preserve explicit nulls separately from omitted bundle fields.
fn present<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::deserialize(deserializer).map(Some)
}
