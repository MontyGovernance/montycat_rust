use crate::errors::MontycatClientError;
use crate::request::utis::functions::is_custom_type;
use crate::traits::RuntimeSchema;
use rayon::prelude::*;
use serde::Serialize;
use serde_json::{Map, Value};
use std::any::type_name;
use std::collections::HashSet;

/// Processes a JSON-serializable value into a JSON string.
///
/// # Arguments
/// - `value: &T` : A reference to the value to be serialized.
///
/// # Returns
/// - `Result<String, MontycatClientError>` : The serialized JSON string or an error if serialization fails.
///
pub(crate) fn process_json_value<T>(value: &T) -> Result<String, MontycatClientError>
where
    T: Serialize,
{
    let value_to_send: String = simd_json::to_string(value)
        .map_err(|e| MontycatClientError::ClientValueParsingError(e.to_string()))?;

    Ok(value_to_send)
}

/// Message returned when a value to be written has an empty or
/// whitespace-only object field name.
pub(crate) const BLANK_FIELD_NAME_MESSAGE: &str =
    "Field names must not be empty or whitespace-only";

/// Returns `true` if `value` contains, at any depth (including objects nested
/// inside arrays), an object field name that is empty or made only of spaces,
/// tabs, `\n` or `\r`.
///
/// Names such as `" lead"` or `"a b"` are allowed, as are empty-string values.
pub(crate) fn has_blank_field_name(value: &Value) -> bool {
    match value {
        Value::Object(map) => object_has_blank_field_name(map),
        Value::Array(items) => items.iter().any(has_blank_field_name),
        _ => false,
    }
}

fn object_has_blank_field_name(map: &Map<String, Value>) -> bool {
    map.iter().any(|(name, inner)| {
        name.chars().all(|c| matches!(c, ' ' | '\t' | '\n' | '\r')) || has_blank_field_name(inner)
    })
}

/// Refuses a value bound for a write when it has a blank field name.
///
/// Only write paths call this: data already stored with such names stays
/// readable and searchable.
fn ensure_no_blank_field_names(blank: bool) -> Result<(), MontycatClientError> {
    if blank {
        return Err(MontycatClientError::ClientGenericError(
            BLANK_FIELD_NAME_MESSAGE.to_owned(),
        ));
    }
    Ok(())
}

/// Serializes a value for a write (insert without schema), refusing blank
/// field names. Lookups use [`process_json_value`], which does not check.
pub(crate) fn process_write_json_value<T>(value: &T) -> Result<String, MontycatClientError>
where
    T: Serialize,
{
    let json = process_json_value(value)?;
    ensure_no_blank_field_names(json_has_blank_field_name(&json))?;
    Ok(json)
}

/// The same check as [`has_blank_field_name`], on JSON text that is about
/// to be sent: one pass over the bytes, no extra serialization or tree.
/// JSON writes a tab, newline or carriage return in a name as `\t`, `\n`,
/// `\r`, so those escapes count as blank; any other escape is content.
pub(crate) fn json_has_blank_field_name(json: &str) -> bool {
    let bytes = json.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let mut blank = true;
        i += 1;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => {
                    if !matches!(bytes.get(i + 1), Some(b't' | b'n' | b'r')) {
                        blank = false;
                    }
                    i += 2;
                }
                b'"' => break,
                b' ' | b'\t' | b'\n' | b'\r' => i += 1,
                _ => {
                    blank = false;
                    i += 1;
                }
            }
        }
        i += 1;
        if blank {
            let mut j = i;
            while j < bytes.len() && matches!(bytes[j], b' ' | b'\t' | b'\n' | b'\r') {
                j += 1;
            }
            if j < bytes.len() && bytes[j] == b':' {
                return true;
            }
        }
    }
    false
}

/// Serialize an update value while converting Rust `Timestamp` fields from
/// their serde wrapper (`{"timestamp": "..."}`) to the top-level string form
/// accepted by update operations. Canonical nested `timestamps` maps pass
/// through unchanged.
pub(crate) fn process_update_value<T>(value: &T) -> Result<String, MontycatClientError>
where
    T: Serialize,
{
    let mut serialized = serde_json::to_value(value)
        .map_err(|e| MontycatClientError::ClientValueParsingError(e.to_string()))?;

    ensure_no_blank_field_names(has_blank_field_name(&serialized))?;

    if let Some(fields) = serialized.as_object_mut() {
        for field in fields.values_mut() {
            let timestamp = field.as_object().and_then(|wrapper| {
                (wrapper.len() == 1)
                    .then(|| wrapper.get("timestamp"))
                    .flatten()
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            if let Some(timestamp) = timestamp {
                *field = Value::String(timestamp);
            }
        }
    }

    simd_json::to_string(&serialized)
        .map_err(|e| MontycatClientError::ClientValueParsingError(e.to_string()))
}

/// Processes a value into a JSON string, handling special fields for pointers and timestamps.
///
/// # Arguments
/// - `value: T` : The value to be processed.
///
/// # Returns
/// - `Result<String, MontycatClientError>` : The processed JSON string or an error if processing fails.
///
pub(crate) fn process_value<T>(value: T) -> Result<String, MontycatClientError>
where
    T: Serialize + RuntimeSchema,
{
    let pointer_and_timestamp_fields: Vec<(&'static str, &'static str)> =
        value.pointer_and_timestamp_fields();
    let mut val_as_map: Map<String, Value> = Map::new();

    if !pointer_and_timestamp_fields.is_empty() {
        let mut pointers: Map<String, Value> = Map::new();
        let mut timestamps: Map<String, Value> = Map::new();

        let val_as_serde = serde_json::to_value(&value)
            .map_err(|e| MontycatClientError::ClientValueParsingError(e.to_string()))?;

        if let Some(obj) = val_as_serde.as_object() {
            val_as_map = obj.to_owned();
        }

        let mut removal: Vec<&str> = Vec::new();

        for (field_name, field_type) in pointer_and_timestamp_fields {
            if let Some(field_value) = val_as_map.get(field_name) {
                if field_type == "Pointer" {
                    let pointing_key = field_value.get("key");
                    let pointing_keyspace = field_value.get("keyspace");

                    match (pointing_key, pointing_keyspace) {
                        (Some(key), Some(keyspace)) => {
                            let content: Value = serde_json::json!([keyspace, key]);

                            pointers.insert(field_name.to_string(), content);
                        }
                        _ => {
                            return Err(MontycatClientError::ClientNoValidInputProvided);
                        }
                    }

                    removal.push(field_name);
                } else if field_type == "Timestamp" {
                    let timestamp_value: &Value = field_value
                        .get("timestamp")
                        .ok_or(MontycatClientError::ClientNoValidInputProvided)?;

                    timestamps.insert(field_name.to_string(), timestamp_value.clone());
                    removal.push(field_name);
                }
            }
        }

        for field in removal {
            val_as_map.remove(field);
        }

        if !pointers.is_empty() {
            val_as_map.insert("pointers".into(), pointers.into());
        }

        if !timestamps.is_empty() {
            val_as_map.insert("timestamps".into(), timestamps.into());
        }
    }

    let value_to_send: String = {
        if val_as_map.is_empty() {
            simd_json::to_string(&value)
                .map_err(|e| MontycatClientError::ClientValueParsingError(e.to_string()))?
        } else {
            simd_json::to_string(&val_as_map)
                .map_err(|e| MontycatClientError::ClientValueParsingError(e.to_string()))?
        }
    };
    ensure_no_blank_field_names(json_has_blank_field_name(&value_to_send))?;

    Ok(value_to_send)
}

/// Determines the Montycat field type for a given Rust type name.
///
/// # Arguments
/// * `field_type: &str` - The name of the Rust type.
///
/// # Returns
/// * `Result<&'static str, MontycatClientError>` - The corresponding Montycat field type or an error if the type is unsupported.
///
pub(crate) fn define_type(field_type: &str) -> Result<(&'static str, bool), MontycatClientError> {
    let cleaned = field_type.replace(' ', "");

    let mut nullable = false;

    // Detect Option<T>
    if let Some(inner) = cleaned
        .strip_prefix("Option<")
        .and_then(|s| s.strip_suffix('>'))
    {
        let inner_type = define_type(inner)?;
        nullable = true;
        return Ok((inner_type.0, nullable));
    }

    let ty = match cleaned.as_str() {
        // Strings
        "String" | "&str" | "char" => "String",

        // Numbers
        "i8" | "i16" | "i32" | "i64" | "i128" | "u8" | "u16" | "u32" | "u64" | "u128" | "isize"
        | "usize" | "f32" | "f64" => "Number",

        // Boolean
        "bool" => "Boolean",

        // Collections
        s if s.starts_with("Vec<") => "Array",
        s if s.starts_with("HashSet<") => "Array",
        s if s.starts_with("BTreeSet<") => "Array",

        s if s.starts_with("HashMap<") => "Object",
        s if s.starts_with("BTreeMap<") => "Object",

        // Custom types
        "Pointer" => "Pointer",
        "Timestamp" => "Timestamp",

        _ => {
            return Err(MontycatClientError::ClientUnsupportedFieldType(
                field_type.to_owned(),
            ));
        }
    };

    Ok((ty, nullable))
}

/// Processes a bulk of JSON-serializable values into per-value JSON strings and an optional schema.
///
/// Each value is serialized individually — the server's `insert_bulk` command
/// takes `bulk_values: Vec<String>` and creates one record per element
/// (matching the Python/Node clients). Serializing the whole vector into one
/// string would store a single record whose value is the array.
///
/// # Arguments
/// - `values: Vec<T>` : A vector of values to be processed.
///
/// # Returns
/// - `Result<(Vec<String>, Option<String>), MontycatClientError>` : The per-value JSON strings and an optional schema, or an error if processing fails.
///
pub(crate) async fn process_bulk_values<T>(
    values: Vec<T>,
) -> Result<(Vec<String>, Option<String>), MontycatClientError>
where
    T: Serialize + RuntimeSchema + Send + 'static,
{
    let res: (Vec<String>, Option<String>) = tokio::task::spawn_blocking(move || {
        let serialized_and_schemas: Result<Vec<(String, Option<String>)>, MontycatClientError> =
            values
                .into_par_iter()
                .map(|val| {
                    let serialized = process_value(val)?;
                    let type_name_retrieved: &str = type_name::<T>();
                    let schema = is_custom_type(type_name_retrieved).map(|s| s.to_string());
                    Ok((serialized, schema))
                })
                .collect();

        let serialized_and_schemas = serialized_and_schemas?;

        let serialized_values: Vec<String> = serialized_and_schemas
            .iter()
            .map(|(s, _)| s.clone())
            .collect();
        let schemas: HashSet<String> = serialized_and_schemas
            .iter()
            .filter_map(|(_, s)| s.clone())
            .collect();

        let schema = match schemas.len() {
            0 => None,
            1 => Some(schemas.into_iter().next().unwrap()),
            _ => return Err(MontycatClientError::ClientMultipleSchemasFound),
        };

        Ok((serialized_values, schema))
    })
    .await
    .map_err(|e| MontycatClientError::ClientAsyncRuntimeError(e.to_string()))??;

    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::{
        BLANK_FIELD_NAME_MESSAGE, has_blank_field_name, process_json_value, process_update_value,
        process_value, process_write_json_value,
    };
    use crate::Timestamp;
    use crate::errors::MontycatClientError;
    use crate::traits::RuntimeSchema;
    use serde::Serialize;
    use serde_json::json;

    #[derive(Serialize)]
    struct TimestampUpdate {
        title: &'static str,
        modifiedon: Timestamp,
    }

    #[test]
    fn update_serialization_unwraps_timestamp_fields() {
        let serialized = process_update_value(&TimestampUpdate {
            title: "updated",
            modifiedon: Timestamp::new("2026-09-15 19:09:09"),
        })
        .unwrap();

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&serialized).unwrap(),
            serde_json::json!({
                "title": "updated",
                "modifiedon": "2026-09-15 19:09:09"
            })
        );
    }

    #[test]
    fn update_serialization_preserves_nested_timestamp_maps() {
        let value = serde_json::json!({
            "timestamps": {"modifiedon": "2026-09-15 19:09:09"}
        });

        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&process_update_value(&value).unwrap())
                .unwrap(),
            value
        );
    }

    #[test]
    fn text_check_matches_tree_check() {
        use super::json_has_blank_field_name;
        for value in [
            json!({"": 1}),
            json!({" ": 1}),
            json!({"\t\n\r ": 1}),
            json!({"a": {" ": 1}}),
            json!({"a": [{"": 2}]}),
            json!({"a": "", "b": " "}),
            json!({" lead": 1, "a b": 2}),
            json!({"\\t": 1}),
            json!({"a": "\"\":1"}),
            json!({"x\\": "", "y": 1}),
        ] {
            let text = serde_json::to_string(&value).unwrap();
            assert_eq!(
                json_has_blank_field_name(&text),
                has_blank_field_name(&value),
                "{text}"
            );
        }
    }

    #[test]
    fn blank_field_names_are_detected_at_any_depth() {
        for value in [
            json!({"": 1}),
            json!({"": "value", "key838": "value"}),
            json!({" ": 1}),
            json!({"\t\n\r ": 1}),
            json!({"a": {" ": 1}}),
            json!({"a": [{"": 2}]}),
            json!({"a": [1, [{"b": {"": null}}]]}),
            json!([{"": 1}]),
        ] {
            assert!(has_blank_field_name(&value), "{value}");
        }
    }

    #[test]
    fn non_blank_field_names_and_empty_values_are_allowed() {
        for value in [
            json!({"a": ""}),
            json!({" lead": 1, "a b": 2, "trail ": 3}),
            json!({"a": {"b": [{"c": ""}]}}),
            json!(""),
            json!([]),
            json!({}),
            json!(42),
        ] {
            assert!(!has_blank_field_name(&value), "{value}");
        }
    }

    fn assert_blank_error(result: Result<String, MontycatClientError>) {
        match result {
            Err(MontycatClientError::ClientGenericError(msg)) => {
                assert_eq!(msg, BLANK_FIELD_NAME_MESSAGE)
            }
            other => panic!("expected blank field name error, got {other:?}"),
        }
    }

    #[derive(Serialize)]
    struct RenamedToBlank {
        #[serde(rename = "")]
        name: String,
        ok: String,
    }

    impl RuntimeSchema for RenamedToBlank {
        fn pointer_and_timestamp_fields(&self) -> Vec<(&'static str, &'static str)> {
            Vec::new()
        }
        fn field_names_and_types(&self) -> Vec<(&'static str, &'static str)> {
            Vec::new()
        }
        fn schema_params() -> (
            std::collections::HashMap<&'static str, &'static str>,
            &'static str,
        ) {
            (std::collections::HashMap::new(), "Test")
        }
    }

    #[derive(Serialize)]
    struct NestedWithTimestamp {
        nested: serde_json::Value,
        created: Timestamp,
    }

    impl RuntimeSchema for NestedWithTimestamp {
        fn pointer_and_timestamp_fields(&self) -> Vec<(&'static str, &'static str)> {
            vec![("created", "Timestamp")]
        }
        fn field_names_and_types(&self) -> Vec<(&'static str, &'static str)> {
            Vec::new()
        }
        fn schema_params() -> (
            std::collections::HashMap<&'static str, &'static str>,
            &'static str,
        ) {
            (std::collections::HashMap::new(), "Test")
        }
    }

    #[test]
    fn insert_serialization_refuses_blank_field_names() {
        assert_blank_error(process_value(RenamedToBlank {
            name: "x".into(),
            ok: "y".into(),
        }));
        assert_blank_error(process_value(NestedWithTimestamp {
            nested: json!({"a": [{" ": 1}]}),
            created: Timestamp::new("2026-09-15 19:09:09"),
        }));
        assert!(
            process_value(NestedWithTimestamp {
                nested: json!({" lead": ""}),
                created: Timestamp::new("2026-09-15 19:09:09"),
            })
            .is_ok()
        );
    }

    #[test]
    fn no_schema_insert_serialization_refuses_blank_field_names() {
        assert_blank_error(process_write_json_value(&json!({"": "value"})));
        assert_blank_error(process_write_json_value(&json!({"a": {"\t": 1}})));
        assert!(process_write_json_value(&json!({"a": ""})).is_ok());
        assert!(process_write_json_value(&"plain string").is_ok());
    }

    #[test]
    fn update_serialization_refuses_blank_field_names() {
        assert_blank_error(process_update_value(&json!({"": 1})));
        assert_blank_error(process_update_value(&json!({"a": [{"": 2}]})));
        assert!(process_update_value(&json!({"a b": ""})).is_ok());
    }

    #[test]
    fn lookup_serialization_still_allows_blank_field_names() {
        assert!(process_json_value(&json!({"": "value"})).is_ok());
    }
}
