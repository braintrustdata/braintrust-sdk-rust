use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fmt;

use crate::error::{BraintrustError, Result};
use crate::ids::{lower_hex, RowId, SpanId, TraceId};
use crate::types::{ParentSpanInfo, ParentSpanRepr, SpanObjectType};

const ENCODING_VERSION_V3: u8 = 3;
const ENCODING_VERSION_V4: u8 = 4;

/// Field IDs for binary encoding
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)] // All variants intentionally end with "Id"
enum FieldId {
    ObjectId = 1,
    RowId = 2,
    SpanId = 3,
    RootSpanId = 4,
}

impl FieldId {
    fn from_u8(value: u8) -> Option<Self> {
        match value {
            1 => Some(FieldId::ObjectId),
            2 => Some(FieldId::RowId),
            3 => Some(FieldId::SpanId),
            4 => Some(FieldId::RootSpanId),
            _ => None,
        }
    }

    fn field_name(&self) -> &'static str {
        match self {
            FieldId::ObjectId => "object_id",
            FieldId::RowId => "row_id",
            FieldId::SpanId => "span_id",
            FieldId::RootSpanId => "root_span_id",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProjectLogsIdentifier {
    ObjectId(String),
    ProjectName(String),
}

/// Internal structure for deserializing project logs metadata from
/// `compute_object_metadata_args`.
#[derive(Debug, Clone, Default, Deserialize)]
struct ProjectLogsMetadataArgs {
    project_id: Option<String>,
    project_name: Option<String>,
}

/// A reference to a span, or to a destination for new spans, that can be passed
/// between services and SDKs as an opaque string.
///
/// # Format
///
/// [`SpanComponents::to_str`] writes the V4 encoding shared with the Python and
/// TypeScript SDKs. W3C-form span and trace IDs (see [`SpanId::is_w3c`]) are
/// stored as 8 and 16 raw bytes. Every other field, including legacy IDs and
/// all row IDs, is stored in a JSON remainder and read back verbatim.
///
/// [`SpanComponents::parse`] accepts V4 and the earlier V3 encoding, where IDs
/// may be dashed UUIDs. The V1 and V2 encodings are rejected.
///
/// # Identities
///
/// Braintrust gives each logged span three separate identities:
///
/// - a [`RowId`] names the stored row, and is what feedback and updates target;
/// - a [`SpanId`] names the span within its trace, and is what children list in
///   `span_parents`;
/// - a [`TraceId`] names the whole trace, and is written as `root_span_id`.
///
/// An exported span carries all three. A destination-only reference, such as
/// an exported experiment, carries none of them.
///
/// The SDK generates span IDs as 8 random bytes and trace IDs as UUIDv7 bytes,
/// both as lowercase hex without dashes (16 and 32 characters). These are the
/// W3C trace-context `parent-id` and `trace-id` forms used by the other
/// Braintrust SDKs, so they can be carried in a `traceparent` header. A root
/// span gets a trace ID distinct from its span ID. Row IDs are UUIDv4 strings
/// and are otherwise opaque.
///
/// Spans written by older SDKs, or with caller-chosen IDs, may use other forms,
/// such as dashed UUIDs where a root span's ID doubles as the trace ID. These
/// are accepted as legacy IDs and kept verbatim. [`SpanId::is_w3c`] and
/// [`TraceId::is_w3c`] tell the two apart.
///
/// # Persistence
///
/// The exported string, and each ID's [`as_str`](SpanId::as_str) value, are
/// safe to persist. Parsing a persisted value yields an equal ID, and later SDK
/// versions keep reading the V3 and V4 encodings.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpanComponents {
    /// The type of object this span belongs to
    pub(crate) object_type: SpanObjectType,

    /// Object ID (experiment_id, project_id, or prompt_session_id depending on object_type)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) object_id: Option<String>,

    /// Metadata arguments for computing object metadata
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) compute_object_metadata_args: Option<Map<String, Value>>,

    /// The stored row, targeted by feedback and updates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) row_id: Option<RowId>,

    /// The span within its trace.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) span_id: Option<SpanId>,

    /// The trace, written as `root_span_id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) root_span_id: Option<TraceId>,

    /// Direct parent span IDs for this span.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) span_parents: Option<Vec<SpanId>>,

    /// Event data to propagate to child spans (e.g., prompt versions, metadata)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) propagated_event: Option<Map<String, Value>>,
}

impl SpanComponents {
    /// Start an export for the given object type.
    pub fn new(object_type: SpanObjectType) -> Self {
        Self {
            object_type,
            object_id: None,
            compute_object_metadata_args: None,
            row_id: None,
            span_id: None,
            root_span_id: None,
            span_parents: None,
            propagated_event: None,
        }
    }

    /// The kind of object that stores the span.
    pub fn object_type(&self) -> SpanObjectType {
        self.object_type
    }

    /// The destination's object ID.
    pub fn object_id(&self) -> Option<&str> {
        self.object_id.as_deref()
    }

    /// Set the destination's object ID, or clear it with `None`.
    pub fn set_object_id(&mut self, object_id: Option<String>) {
        self.object_id = object_id;
    }

    /// Arguments for resolving the destination when no object ID is available.
    pub fn compute_object_metadata_args(&self) -> Option<&Map<String, Value>> {
        self.compute_object_metadata_args.as_ref()
    }

    /// Set or clear the arguments for resolving the destination.
    pub fn set_compute_object_metadata_args(
        &mut self,
        compute_object_metadata_args: Option<Map<String, Value>>,
    ) {
        self.compute_object_metadata_args = compute_object_metadata_args;
    }

    /// The row targeted by span updates and feedback.
    pub fn row_id(&self) -> Option<&RowId> {
        self.row_id.as_ref()
    }

    /// Set the row ID, or clear it with `None`.
    pub fn set_row_id(&mut self, row_id: Option<RowId>) {
        self.row_id = row_id;
    }

    /// The span's ID within its trace.
    pub fn span_id(&self) -> Option<&SpanId> {
        self.span_id.as_ref()
    }

    /// Set the span ID, or clear it with `None`.
    pub fn set_span_id(&mut self, span_id: Option<SpanId>) {
        self.span_id = span_id;
    }

    /// The trace ID carried as the root span ID.
    pub fn root_span_id(&self) -> Option<&TraceId> {
        self.root_span_id.as_ref()
    }

    /// Set the trace ID, or clear it with `None`.
    pub fn set_root_span_id(&mut self, root_span_id: Option<TraceId>) {
        self.root_span_id = root_span_id;
    }

    /// The span's direct parents.
    pub fn span_parents(&self) -> Option<&[SpanId]> {
        self.span_parents.as_deref()
    }

    /// Set the direct parent IDs, or clear them with `None`.
    pub fn set_span_parents(&mut self, span_parents: Option<Vec<SpanId>>) {
        self.span_parents = span_parents;
    }

    /// Event data inherited by child spans.
    pub fn propagated_event(&self) -> Option<&Map<String, Value>> {
        self.propagated_event.as_ref()
    }

    /// Set the event inherited by child spans, or clear it with `None`.
    pub fn set_propagated_event(&mut self, propagated_event: Option<Map<String, Value>>) {
        self.propagated_event = propagated_event;
    }

    /// Parse an exported string in the V3 or V4 encoding.
    ///
    /// IDs are validated as [`RowId`], [`SpanId`] and [`TraceId`]. Legacy IDs
    /// are kept verbatim.
    pub fn parse(s: &str) -> Result<Self> {
        let bytes = BASE64
            .decode(s)
            .map_err(|e| BraintrustError::InvalidConfig(format!("Invalid base64: {}", e)))?;

        if bytes.is_empty() {
            return Err(BraintrustError::InvalidConfig(
                "Empty SpanComponents string".to_string(),
            ));
        }

        let version = bytes[0];

        match version {
            ENCODING_VERSION_V3 => Self::parse_v3(&bytes),
            ENCODING_VERSION_V4 => Self::parse_v4(&bytes),
            v if v < ENCODING_VERSION_V3 => Err(BraintrustError::InvalidConfig(format!(
                "Unsupported legacy SpanComponents encoding version: {v}. This SDK reads versions {ENCODING_VERSION_V3} and {ENCODING_VERSION_V4}"
            ))),
            _ => Err(BraintrustError::InvalidConfig(format!(
                "Unsupported SpanComponents encoding version: {}. This SDK supports versions up to {}",
                version, ENCODING_VERSION_V4
            ))),
        }
    }

    /// Encode in the V4 format, which the Python and TypeScript SDKs read.
    pub fn to_str(&self) -> String {
        let mut buffers: Vec<Vec<u8>> = Vec::new();

        // Version and object type
        buffers.push(vec![ENCODING_VERSION_V4, self.object_type as u8]);

        // Collect hex-encodable fields
        let mut hex_entries: Vec<Vec<u8>> = Vec::new();
        let mut json_obj = Map::new();

        // Keep UUID fields in the JSON remainder for compatibility with the JS SDK.
        if let Some(ref object_id) = self.object_id {
            json_obj.insert("object_id".to_string(), Value::String(object_id.clone()));
        }

        if let Some(ref row_id) = self.row_id {
            json_obj.insert("row_id".to_string(), Value::String(row_id.to_string()));
        }

        // Only canonical W3C IDs use the binary form, so that every ID decodes to
        // exactly the string that was encoded.
        if let Some(ref span_id) = self.span_id {
            if let Some(hex_bytes) = span_id.w3c_bytes() {
                let mut entry = vec![FieldId::SpanId as u8];
                entry.extend_from_slice(&hex_bytes);
                hex_entries.push(entry);
            } else {
                json_obj.insert("span_id".to_string(), Value::String(span_id.to_string()));
            }
        }

        if let Some(ref root_span_id) = self.root_span_id {
            if let Some(hex_bytes) = root_span_id.w3c_bytes() {
                let mut entry = vec![FieldId::RootSpanId as u8];
                entry.extend_from_slice(&hex_bytes);
                hex_entries.push(entry);
            } else {
                json_obj.insert(
                    "root_span_id".to_string(),
                    Value::String(root_span_id.to_string()),
                );
            }
        }

        // Number of hex entries
        buffers.push(vec![hex_entries.len() as u8]);

        // Append hex entries
        for entry in hex_entries {
            buffers.push(entry);
        }

        // Add JSON remainder if needed
        if let Some(ref args) = self.compute_object_metadata_args {
            json_obj.insert(
                "compute_object_metadata_args".to_string(),
                Value::Object(args.clone()),
            );
        }
        if let Some(ref event) = self.propagated_event {
            json_obj.insert("propagated_event".to_string(), Value::Object(event.clone()));
        }
        if let Some(ref span_parents) = self.span_parents {
            json_obj.insert(
                "span_parents".to_string(),
                Value::Array(
                    span_parents
                        .iter()
                        .map(|parent| Value::String(parent.to_string()))
                        .collect(),
                ),
            );
        }

        if !json_obj.is_empty() {
            let json_str = serde_json::to_string(&json_obj).unwrap();
            buffers.push(json_str.into_bytes());
        }

        // Concatenate all buffers
        let total_len: usize = buffers.iter().map(|b| b.len()).sum();
        let mut result = Vec::with_capacity(total_len);
        for buffer in buffers {
            result.extend(buffer);
        }

        BASE64.encode(&result)
    }

    /// Parse V3 format
    fn parse_v3(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 2 {
            return Err(BraintrustError::InvalidConfig(
                "Invalid V3 SpanComponents: too short".to_string(),
            ));
        }

        let object_type = SpanObjectType::from_u8(bytes[1]).ok_or_else(|| {
            BraintrustError::InvalidConfig(format!("Invalid object_type: {}", bytes[1]))
        })?;

        // V3 format: version + object_type + num_uuid_fields + uuid_entries + json_remainder
        let num_uuid_fields = bytes[2];
        let mut offset = 3;
        let mut json_obj = Map::new();

        json_obj.insert("object_type".to_string(), Value::Number(bytes[1].into()));

        // Parse UUID fields (each is 1 byte field_id + 16 bytes UUID)
        for _ in 0..num_uuid_fields {
            if offset + 17 > bytes.len() {
                return Err(BraintrustError::InvalidConfig(
                    "Invalid V3 SpanComponents: truncated UUID field".to_string(),
                ));
            }

            let field_id = FieldId::from_u8(bytes[offset]).ok_or_else(|| {
                BraintrustError::InvalidConfig(format!("Invalid field_id: {}", bytes[offset]))
            })?;

            let uuid_bytes = &bytes[offset + 1..offset + 17];
            let uuid_str = format_uuid(uuid_bytes);
            json_obj.insert(field_id.field_name().to_string(), Value::String(uuid_str));

            offset += 17;
        }

        // Parse JSON remainder
        if offset < bytes.len() {
            let json_str = std::str::from_utf8(&bytes[offset..]).map_err(|e| {
                BraintrustError::InvalidConfig(format!("Invalid UTF-8 in JSON: {}", e))
            })?;
            let remainder: Map<String, Value> = serde_json::from_str(json_str)
                .map_err(|e| BraintrustError::InvalidConfig(format!("Invalid JSON: {}", e)))?;
            json_obj.extend(remainder);
        }

        // Convert json_obj to SpanComponents
        Self::from_json_obj(json_obj, object_type)
    }

    /// Parse V4 format
    fn parse_v4(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 3 {
            return Err(BraintrustError::InvalidConfig(
                "Invalid V4 SpanComponents: too short".to_string(),
            ));
        }

        let object_type = SpanObjectType::from_u8(bytes[1]).ok_or_else(|| {
            BraintrustError::InvalidConfig(format!("Invalid object_type: {}", bytes[1]))
        })?;

        let num_hex_entries = bytes[2];
        let mut offset = 3;
        let mut json_obj = Map::new();

        json_obj.insert("object_type".to_string(), Value::Number(bytes[1].into()));

        // Parse hex entries
        for _ in 0..num_hex_entries {
            if offset >= bytes.len() {
                return Err(BraintrustError::InvalidConfig(
                    "Invalid V4 SpanComponents: truncated hex entry".to_string(),
                ));
            }

            let field_id = FieldId::from_u8(bytes[offset]).ok_or_else(|| {
                BraintrustError::InvalidConfig(format!("Invalid field_id: {}", bytes[offset]))
            })?;
            offset += 1;

            let (hex_str, bytes_consumed) = match field_id {
                FieldId::SpanId => {
                    // 8-byte span ID
                    if offset + 8 > bytes.len() {
                        return Err(BraintrustError::InvalidConfig(
                            "Invalid V4 SpanComponents: truncated span_id".to_string(),
                        ));
                    }
                    let hex_bytes = &bytes[offset..offset + 8];
                    (lower_hex(hex_bytes), 8)
                }
                FieldId::RootSpanId => {
                    // 16-byte trace ID
                    if offset + 16 > bytes.len() {
                        return Err(BraintrustError::InvalidConfig(
                            "Invalid V4 SpanComponents: truncated root_span_id".to_string(),
                        ));
                    }
                    let hex_bytes = &bytes[offset..offset + 16];
                    (lower_hex(hex_bytes), 16)
                }
                _ => {
                    // UUID fields (16 bytes)
                    if offset + 16 > bytes.len() {
                        return Err(BraintrustError::InvalidConfig(
                            "Invalid V4 SpanComponents: truncated UUID field".to_string(),
                        ));
                    }
                    let uuid_bytes = &bytes[offset..offset + 16];
                    (format_uuid(uuid_bytes), 16)
                }
            };

            json_obj.insert(field_id.field_name().to_string(), Value::String(hex_str));
            offset += bytes_consumed;
        }

        // Parse JSON remainder
        if offset < bytes.len() {
            let json_str = std::str::from_utf8(&bytes[offset..]).map_err(|e| {
                BraintrustError::InvalidConfig(format!("Invalid UTF-8 in JSON: {}", e))
            })?;
            let remainder: Map<String, Value> = serde_json::from_str(json_str)
                .map_err(|e| BraintrustError::InvalidConfig(format!("Invalid JSON: {}", e)))?;
            json_obj.extend(remainder);
        }

        Self::from_json_obj(json_obj, object_type)
    }

    /// Convert a JSON object to SpanComponents
    fn from_json_obj(
        mut json_obj: Map<String, Value>,
        object_type: SpanObjectType,
    ) -> Result<Self> {
        Ok(Self {
            object_type,
            object_id: json_obj
                .remove("object_id")
                .and_then(|v| v.as_str().map(String::from)),
            compute_object_metadata_args: json_obj
                .remove("compute_object_metadata_args")
                .and_then(|v| v.as_object().cloned()),
            row_id: take_id(&mut json_obj, "row_id")?,
            span_id: take_id(&mut json_obj, "span_id")?,
            root_span_id: take_id(&mut json_obj, "root_span_id")?,
            span_parents: match json_obj.remove("span_parents") {
                None | Some(Value::Null) => None,
                Some(Value::Array(values)) => Some(
                    values
                        .into_iter()
                        .map(|value| match value {
                            Value::String(value) => Ok(SpanId::new(value)?),
                            _ => Err(BraintrustError::InvalidConfig(
                                "span_parents must be an array of strings".to_string(),
                            )),
                        })
                        .collect::<Result<Vec<_>>>()?,
                ),
                Some(_) => {
                    return Err(BraintrustError::InvalidConfig(
                        "span_parents must be an array of strings".to_string(),
                    ))
                }
            },
            propagated_event: json_obj
                .remove("propagated_event")
                .and_then(|v| v.as_object().cloned()),
        })
    }

    /// Returns the project logs identifier represented by these components.
    ///
    /// This returns `Some` when the components identify a project logs parent by
    /// direct `object_id`, by `project_id` in `compute_object_metadata_args`, or
    /// by `project_name` in `compute_object_metadata_args`, in that order. It
    /// returns `None` when no identifier can be resolved.
    pub fn project_logs_identifier(&self) -> Option<ProjectLogsIdentifier> {
        project_logs_identifier(
            self.object_id.as_deref(),
            self.compute_object_metadata_args.as_ref(),
        )
    }

    /// Converts these components into [`ParentSpanInfo`], resolving project logs
    /// metadata into an object ID when possible.
    ///
    /// Unlike [`SpanComponents::to_parent_span_info`], this helper first checks
    /// `compute_object_metadata_args` for a project logs identifier and promotes a
    /// resolved project ID into `object_id` before building the parent info.
    pub fn to_parent_span_info_resolving_metadata(&self) -> Result<ParentSpanInfo> {
        let mut components = self.clone();
        if matches!(components.object_type, SpanObjectType::ProjectLogs)
            && components.object_id.is_none()
        {
            if let Some(ProjectLogsIdentifier::ObjectId(object_id)) =
                components.project_logs_identifier()
            {
                components.object_id = Some(object_id);
            }
        }

        if components.span_id.is_some() || components.root_span_id.is_some() {
            return components.to_parent_span_info();
        }

        match components.object_type {
            SpanObjectType::Experiment => components
                .object_id
                .map(ParentSpanInfo::experiment)
                .ok_or_else(|| {
                    BraintrustError::InvalidConfig(
                        "object_id required for experiment parent".to_string(),
                    )
                }),
            SpanObjectType::ProjectLogs => match components.project_logs_identifier() {
                Some(ProjectLogsIdentifier::ObjectId(object_id)) => {
                    Ok(ParentSpanInfo::project_logs(object_id))
                }
                Some(ProjectLogsIdentifier::ProjectName(project_name)) => {
                    Ok(ParentSpanInfo::project_logs_by_name(project_name))
                }
                None => Err(BraintrustError::InvalidConfig(
                    "project-log parent requires object_id, project_id, or project_name"
                        .to_string(),
                )),
            },
            SpanObjectType::PlaygroundLogs => components
                .object_id
                .map(ParentSpanInfo::playground_logs)
                .ok_or_else(|| {
                    BraintrustError::InvalidConfig(
                        "object_id required for playground parent".to_string(),
                    )
                }),
        }
    }

    /// Convert SpanComponents to ParentSpanInfo for creating child spans
    pub fn to_parent_span_info(&self) -> Result<ParentSpanInfo> {
        let span_id = self.span_id.clone().ok_or_else(|| {
            BraintrustError::InvalidConfig("span_id required for parent span".to_string())
        })?;
        let root_span_id = self.root_span_id.clone().ok_or_else(|| {
            BraintrustError::InvalidConfig("root_span_id required for parent span".to_string())
        })?;

        match self.object_type {
            SpanObjectType::ProjectLogs => {
                if self.project_logs_identifier().is_none() {
                    return Err(BraintrustError::InvalidConfig(
                        "project-log parent span requires object_id, project_id, or project_name"
                            .to_string(),
                    ));
                }
            }
            SpanObjectType::Experiment | SpanObjectType::PlaygroundLogs => {
                if self.object_id.is_none() {
                    return Err(BraintrustError::InvalidConfig(
                        "object_id required for parent span".to_string(),
                    ));
                }
            }
        }

        Ok(ParentSpanInfo(ParentSpanRepr::FullSpan {
            object_type: self.object_type,
            object_id: self.object_id.clone(),
            compute_object_metadata_args: self.compute_object_metadata_args.clone(),
            span_id,
            root_span_id,
            span_parents: self.span_parents.clone(),
            propagated_event: self.propagated_event.clone(),
        }))
    }

    /// Create SpanComponents from ParentSpanInfo
    pub fn from_parent_span_info(parent: &ParentSpanInfo) -> Option<Self> {
        match parent.repr() {
            ParentSpanRepr::FullSpan {
                object_type,
                object_id,
                compute_object_metadata_args,
                span_id,
                root_span_id,
                span_parents,
                propagated_event,
            } => Some(Self {
                object_type: *object_type,
                object_id: object_id.clone(),
                compute_object_metadata_args: compute_object_metadata_args.clone(),
                row_id: None,
                span_id: Some(span_id.clone()),
                root_span_id: Some(root_span_id.clone()),
                span_parents: span_parents.clone(),
                propagated_event: propagated_event.clone(),
            }),
            _ => None,
        }
    }
}

/// Resolves the project logs identifier from explicit object metadata.
///
/// Resolution prefers a non-empty `object_id`. If that is absent, it falls back
/// to `project_id` in `compute_object_metadata_args`, then to `project_name`.
/// Returns `None` when none of those values are present and non-empty.
///
/// # Examples
///
/// ```
/// use braintrust_sdk_rust::{project_logs_identifier, ProjectLogsIdentifier};
/// use serde_json::{Map, Value};
///
/// let mut args = Map::new();
/// args.insert("project_name".to_string(), Value::String("demo".to_string()));
///
/// assert_eq!(
///     project_logs_identifier(None, Some(&args)),
///     Some(ProjectLogsIdentifier::ProjectName("demo".to_string()))
/// );
/// ```
pub fn project_logs_identifier(
    object_id: Option<&str>,
    compute_object_metadata_args: Option<&Map<String, Value>>,
) -> Option<ProjectLogsIdentifier> {
    if let Some(object_id) = object_id.filter(|object_id| !object_id.is_empty()) {
        return Some(ProjectLogsIdentifier::ObjectId(object_id.to_string()));
    }

    let args = compute_object_metadata_args?;
    let metadata: ProjectLogsMetadataArgs =
        serde_json::from_value(Value::Object(args.clone())).ok()?;

    metadata
        .project_id
        .filter(|project_id| !project_id.is_empty())
        .map(ProjectLogsIdentifier::ObjectId)
        .or_else(|| {
            metadata
                .project_name
                .filter(|project_name| !project_name.is_empty())
                .map(ProjectLogsIdentifier::ProjectName)
        })
}

impl fmt::Display for SpanComponents {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.to_str())
    }
}

impl std::str::FromStr for SpanComponents {
    type Err = BraintrustError;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// Read an optional ID field. A null or missing field is absent; any other
/// non-string or invalid value is an error.
fn take_id<T>(json_obj: &mut Map<String, Value>, field: &str) -> Result<Option<T>>
where
    T: TryFrom<String, Error = crate::InvalidId>,
{
    match json_obj.remove(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(id)) => Ok(Some(T::try_from(id)?)),
        Some(_) => Err(BraintrustError::InvalidConfig(format!(
            "{field} must be a string"
        ))),
    }
}

/// Format 16 bytes as a UUID string with hyphens
fn format_uuid(bytes: &[u8]) -> String {
    if bytes.len() != 16 {
        return lower_hex(bytes);
    }

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ParentSpanKind;
    use uuid::Uuid;

    fn project_metadata(key: &str, value: &str) -> Map<String, Value> {
        Map::from_iter([(key.to_string(), Value::String(value.to_string()))])
    }

    #[test]
    fn test_span_components_roundtrip() {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("550e8400-e29b-41d4-a716-446655440000".to_string());
        components.span_id = Some("0123456789abcdef".parse().unwrap());
        components.root_span_id = Some("0123456789abcdef0123456789abcdef".parse().unwrap());
        components.span_parents = Some(vec!["parent-a".parse().unwrap()]);

        let encoded = components.to_str();
        let decoded = SpanComponents::parse(&encoded).unwrap();

        assert_eq!(decoded.object_type, SpanObjectType::ProjectLogs);
        assert_eq!(decoded.object_id, components.object_id);
        assert_eq!(decoded.span_id, components.span_id);
        assert_eq!(decoded.root_span_id, components.root_span_id);
        assert_eq!(decoded.span_parents, components.span_parents);
    }

    #[test]
    fn test_v4_uuid_fields_use_json_encoding() {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("550e8400-e29b-41d4-a716-446655440000".to_string());
        components.row_id = Some("123e4567-e89b-12d3-a456-426614174000".parse().unwrap());

        let bytes = BASE64.decode(components.to_str()).unwrap();

        assert_eq!(bytes[..3], [ENCODING_VERSION_V4, 2, 0]);
        let json: Value = serde_json::from_slice(&bytes[3..]).unwrap();
        assert_eq!(
            json["object_id"],
            Value::String("550e8400-e29b-41d4-a716-446655440000".to_string())
        );
        assert_eq!(
            json["row_id"],
            Value::String("123e4567-e89b-12d3-a456-426614174000".to_string())
        );
    }

    #[test]
    fn test_parse_v4_binary_uuid_fields_for_backward_compatibility() {
        let mut bytes = vec![
            ENCODING_VERSION_V4,
            SpanObjectType::ProjectLogs as u8,
            2,
            FieldId::ObjectId as u8,
        ];
        bytes.extend([0x55, 0x0e, 0x84, 0x00, 0xe2, 0x9b, 0x41, 0xd4]);
        bytes.extend([0xa7, 0x16, 0x44, 0x66, 0x55, 0x44, 0x00, 0x00]);
        bytes.push(FieldId::RowId as u8);
        bytes.extend([0x12, 0x3e, 0x45, 0x67, 0xe8, 0x9b, 0x12, 0xd3]);
        bytes.extend([0xa4, 0x56, 0x42, 0x66, 0x14, 0x17, 0x40, 0x00]);

        let decoded = SpanComponents::parse(&BASE64.encode(bytes)).unwrap();

        assert_eq!(
            decoded.object_id.as_deref(),
            Some("550e8400-e29b-41d4-a716-446655440000")
        );
        assert_eq!(
            decoded.row_id.as_ref().map(|id| id.as_str()),
            Some("123e4567-e89b-12d3-a456-426614174000")
        );
    }

    // Produced by the Python SDK and pinned in the TypeScript SDK's
    // `span_identifier_v4.test.ts` ("parse interop with python slug").
    const PYTHON_V4_SLUG: &str =
        "BAICAxI0VniQq83vBKGyw9Tl9niQEjRWeKvN7wF7Im9iamVjdF9pZCI6InRlc3QtcHJvamVjdC1pZCIsInJvd19pZCI6InRlc3Qtcm93LWlkIn0=";

    #[test]
    fn v4_encoding_matches_the_other_sdks_byte_for_byte() {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("test-project-id".to_string());
        components.row_id = Some("test-row-id".parse().unwrap());
        components.span_id = Some("1234567890abcdef".parse().unwrap());
        components.root_span_id = Some("a1b2c3d4e5f6789012345678abcdef01".parse().unwrap());

        assert_eq!(components.to_str(), PYTHON_V4_SLUG);

        let decoded = SpanComponents::parse(PYTHON_V4_SLUG).unwrap();
        assert_eq!(decoded.object_type, SpanObjectType::ProjectLogs);
        assert_eq!(decoded.object_id.as_deref(), Some("test-project-id"));
        assert_eq!(decoded.row_id, components.row_id);
        assert_eq!(decoded.span_id, components.span_id);
        assert_eq!(decoded.root_span_id, components.root_span_id);
        assert!(decoded.span_id.unwrap().is_w3c());
        assert!(decoded.root_span_id.unwrap().is_w3c());
    }

    #[test]
    fn legacy_v3_uuid_ids_parse_and_round_trip_verbatim() {
        // A V3 export from an SDK using legacy UUID ids, where the root span's ID
        // is also the trace ID. Layout: version, object type, entry count, then
        // field id + 16 UUID bytes per entry.
        let object = Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let row = Uuid::parse_str("123e4567-e89b-12d3-a456-426614174000").unwrap();
        let span = Uuid::parse_str("9b2f4c1e-7a3d-4e5f-8a6b-1c2d3e4f5a6b").unwrap();
        let mut bytes = vec![ENCODING_VERSION_V3, SpanObjectType::Experiment as u8, 4];
        for (field, uuid) in [
            (FieldId::ObjectId, object),
            (FieldId::RowId, row),
            (FieldId::SpanId, span),
            (FieldId::RootSpanId, span),
        ] {
            bytes.push(field as u8);
            bytes.extend_from_slice(uuid.as_bytes());
        }

        let decoded = SpanComponents::parse(&BASE64.encode(bytes)).unwrap();

        let span_id = decoded.span_id.clone().unwrap();
        let root_span_id = decoded.root_span_id.clone().unwrap();
        assert_eq!(span_id, "9b2f4c1e-7a3d-4e5f-8a6b-1c2d3e4f5a6b");
        assert_eq!(root_span_id, "9b2f4c1e-7a3d-4e5f-8a6b-1c2d3e4f5a6b");
        assert!(!span_id.is_w3c());
        assert_eq!(
            decoded.row_id.as_ref().map(|id| id.as_str()),
            Some("123e4567-e89b-12d3-a456-426614174000")
        );

        // Re-exported as V4, legacy ids travel verbatim in the JSON remainder.
        let reencoded = SpanComponents::parse(&decoded.to_str()).unwrap();
        assert_eq!(reencoded.span_id, decoded.span_id);
        assert_eq!(reencoded.root_span_id, decoded.root_span_id);
        assert_eq!(reencoded.row_id, decoded.row_id);
        assert_eq!(reencoded.object_id, decoded.object_id);
    }

    #[test]
    fn only_canonical_w3c_ids_use_the_binary_form() {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("project".to_string());
        // Uppercase hex would decode as lowercase from the binary form.
        components.span_id = Some("0123456789ABCDEF".parse().unwrap());
        components.root_span_id = Some("0123456789abcdef0123456789abcdef".parse().unwrap());

        let bytes = BASE64.decode(components.to_str()).unwrap();
        assert_eq!(bytes[..3], [ENCODING_VERSION_V4, 2, 1]);
        assert_eq!(bytes[3], FieldId::RootSpanId as u8);

        let decoded = SpanComponents::parse(&components.to_str()).unwrap();
        assert_eq!(decoded.span_id, components.span_id);
        assert_eq!(decoded.root_span_id, components.root_span_id);
    }

    #[test]
    fn parse_rejects_pre_v3_encodings_and_invalid_ids() {
        let v2 = BASE64.encode([2u8, 1, 0, 0, 0, 0]);
        assert!(matches!(
            SpanComponents::parse(&v2),
            Err(BraintrustError::InvalidConfig(message)) if message.contains("legacy")
        ));

        let encode = |payload: serde_json::Value| {
            BASE64.encode(
                [
                    vec![ENCODING_VERSION_V4, SpanObjectType::ProjectLogs as u8, 0],
                    serde_json::to_vec(&payload).unwrap(),
                ]
                .concat(),
            )
        };
        for payload in [
            serde_json::json!({ "object_id": "p", "row_id": "" }),
            serde_json::json!({ "object_id": "p", "span_id": 7 }),
            serde_json::json!({ "object_id": "p", "root_span_id": "0".repeat(32) }),
        ] {
            assert!(
                SpanComponents::parse(&encode(payload.clone())).is_err(),
                "{payload}"
            );
        }
        // A zero span id in the binary form is rejected too.
        let mut bytes = vec![ENCODING_VERSION_V4, 2, 1, FieldId::SpanId as u8];
        bytes.extend([0u8; 8]);
        assert!(SpanComponents::parse(&BASE64.encode(bytes)).is_err());
    }

    #[test]
    fn test_span_components_with_propagated_event() {
        let mut components = SpanComponents::new(SpanObjectType::Experiment);
        components.object_id = Some("550e8400-e29b-41d4-a716-446655440000".to_string());

        let mut propagated_event = Map::new();
        propagated_event.insert(
            "prompt_version".to_string(),
            Value::String("v1.2.3".to_string()),
        );
        components.propagated_event = Some(propagated_event);

        let encoded = components.to_str();
        let decoded = SpanComponents::parse(&encoded).unwrap();

        assert_eq!(decoded.object_type, SpanObjectType::Experiment);
        assert!(decoded.propagated_event.is_some());
        let event = decoded.propagated_event.unwrap();
        assert_eq!(
            event.get("prompt_version").and_then(|v| v.as_str()),
            Some("v1.2.3")
        );
    }

    #[test]
    fn test_to_parent_span_info() {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("project-123".to_string());
        components.span_id = Some("span-456".parse().unwrap());
        components.root_span_id = Some("root-789".parse().unwrap());
        components.span_parents = Some(vec!["parent-a".parse().unwrap()]);

        let mut propagated = Map::new();
        propagated.insert(
            "test_key".to_string(),
            Value::String("test_value".to_string()),
        );
        components.propagated_event = Some(propagated);

        let parent = components.to_parent_span_info().unwrap();

        assert_eq!(parent.kind(), ParentSpanKind::Span);
        assert_eq!(parent.object_type(), Some(SpanObjectType::ProjectLogs));
        assert_eq!(parent.object_id(), Some("project-123"));
        assert_eq!(parent.span_id().map(SpanId::as_str), Some("span-456"));
        assert_eq!(parent.root_span_id().map(TraceId::as_str), Some("root-789"));
        assert_eq!(
            parent.span_parents(),
            Some(&["parent-a".parse::<SpanId>().unwrap()][..])
        );
        assert_eq!(
            parent
                .propagated_event()
                .and_then(|event| event.get("test_key"))
                .and_then(|v| v.as_str()),
            Some("test_value")
        );
    }

    #[test]
    fn test_project_logs_identifier_prefers_object_id() {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.object_id = Some("project-object".to_string());
        components.compute_object_metadata_args =
            Some(project_metadata("project_name", "project-name"));

        assert_eq!(
            components.project_logs_identifier(),
            Some(ProjectLogsIdentifier::ObjectId(
                "project-object".to_string()
            ))
        );
    }

    #[test]
    fn test_project_logs_parent_info_from_project_id_metadata() {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.compute_object_metadata_args =
            Some(project_metadata("project_id", "project-id"));

        let parent = components.to_parent_span_info_resolving_metadata().unwrap();
        assert_eq!(parent, ParentSpanInfo::project_logs("project-id"));
    }

    #[test]
    fn test_project_logs_parent_info_from_project_name_metadata() {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.compute_object_metadata_args =
            Some(project_metadata("project_name", "project-name"));

        let parent = components.to_parent_span_info_resolving_metadata().unwrap();
        assert_eq!(parent, ParentSpanInfo::project_logs_by_name("project-name"));
    }

    #[test]
    fn test_full_project_logs_parent_info_fills_project_id_metadata() {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.compute_object_metadata_args =
            Some(project_metadata("project_id", "project-id"));
        components.span_id = Some("span-456".parse().unwrap());
        components.root_span_id = Some("root-789".parse().unwrap());

        let parent = components.to_parent_span_info_resolving_metadata().unwrap();
        assert_eq!(parent.kind(), ParentSpanKind::Span);
        assert_eq!(parent.object_id(), Some("project-id"));
    }

    #[test]
    fn test_full_project_logs_parent_info_preserves_project_name_metadata() {
        let mut components = SpanComponents::new(SpanObjectType::ProjectLogs);
        components.compute_object_metadata_args =
            Some(project_metadata("project_name", "project-name"));
        components.span_id = Some("span-456".parse().unwrap());
        components.root_span_id = Some("root-789".parse().unwrap());

        let parent = components.to_parent_span_info_resolving_metadata().unwrap();
        assert_eq!(parent.kind(), ParentSpanKind::Span);
        assert_eq!(parent.object_id(), None);
        assert_eq!(
            parent.compute_object_metadata_args(),
            Some(&project_metadata("project_name", "project-name"))
        );
    }

    #[test]
    fn test_from_parent_span_info() {
        let mut propagated = Map::new();
        propagated.insert("key".to_string(), Value::String("value".to_string()));

        let parent = ParentSpanInfo::span(
            SpanObjectType::Experiment,
            "span-456".parse().unwrap(),
            "root-789".parse().unwrap(),
        )
        .object_id("exp-123")
        .span_parents(["parent-a".parse().unwrap()])
        .propagated_event(propagated)
        .build();

        let components = SpanComponents::from_parent_span_info(&parent).unwrap();

        assert_eq!(components.object_type, SpanObjectType::Experiment);
        assert_eq!(components.object_id, Some("exp-123".to_string()));
        assert_eq!(components.span_id, Some("span-456".parse().unwrap()));
        assert_eq!(components.root_span_id, Some("root-789".parse().unwrap()));
        assert_eq!(
            components.span_parents,
            Some(vec!["parent-a".parse().unwrap()])
        );
        assert!(components.propagated_event.is_some());
    }

    #[test]
    fn test_parse_v3_json_remainder_preserves_span_parents() {
        let payload = serde_json::json!({
            "object_type": SpanObjectType::ProjectLogs as u8,
            "object_id": "project-123",
            "row_id": "row-123",
            "span_id": "span-123",
            "root_span_id": "root-123",
            "span_parents": ["parent-a"],
        });
        let encoded = BASE64.encode(
            [
                vec![ENCODING_VERSION_V3, SpanObjectType::ProjectLogs as u8, 0],
                serde_json::to_vec(&payload).unwrap(),
            ]
            .concat(),
        );

        let decoded = SpanComponents::parse(&encoded).unwrap();

        assert_eq!(
            decoded.span_parents,
            Some(vec!["parent-a".parse().unwrap()])
        );
    }

    #[test]
    fn test_parse_rejects_invalid_span_parents() {
        let payload = serde_json::json!({
            "object_type": SpanObjectType::ProjectLogs as u8,
            "span_parents": [123],
        });
        let encoded = BASE64.encode(
            [
                vec![ENCODING_VERSION_V4, SpanObjectType::ProjectLogs as u8, 0],
                serde_json::to_vec(&payload).unwrap(),
            ]
            .concat(),
        );

        let err = SpanComponents::parse(&encoded).unwrap_err();
        assert!(matches!(err, BraintrustError::InvalidConfig(_)));
    }
}
