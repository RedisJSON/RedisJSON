use itertools::Itertools;
use std::cell::Cell;
use std::collections::HashMap;
use std::io::Write;
use std::ops::ControlFlow;

use json_path::{
    calc_once, calc_once_projection, calc_once_with_paths, compile,
    json_path::{PTracker, PTrackerElement, Query},
    select_value::{is_equal, SelectValue, SelectValueType, ValueRef},
    visit_once_with_paths,
};
use redis_module::{redisvalue::RedisValueKey, RedisResult, RedisValue};
use serde::Serialize;
use serde_json::Value;

use crate::{
    auto_create::validate_legacy_creation_path,
    commands::{prepare_typed_paths_for_updating, FoundIndex, ObjectLen, Values},
    formatter::{RedisJsonFormatter, ReplyFormatOptions},
    manager::{
        compile_readonly, err_invalid_path, err_json, err_projection_readonly, AddUpdateInfo,
        SetUpdateInfo, UpdateInfo,
    },
    redisjson::{normalize_arr_indices, Path, ReplyFormat, SetOptions},
};

pub struct KeyValue<'a, V: SelectValue> {
    val: ValueRef<'a, V>,
}

thread_local! {
    /// Length of the last compact reply serialized on this thread, by either
    /// `serialize_object` or the native root writer in `to_json_single`. Only a
    /// size hint: the buffer itself is never kept between commands.
    static LAST_REPLY_LEN: Cell<usize> = const { Cell::new(0) };
}

/// Upper bound on the hinted capacity, so one large reply cannot make later small
/// replies allocate a large transient buffer.
const REPLY_HINT_CAP: usize = 1 << 20;

/// Initial capacity for a compact reply: the last reply's length plus 1/8, at least
/// 256 bytes and at most `REPLY_HINT_CAP`. A whole-document reply of similar size to
/// the previous one is then written without the repeated grow-and-copy steps of a
/// buffer that starts small.
fn reply_capacity_hint() -> usize {
    let last = LAST_REPLY_LEN.with(Cell::get);
    last.saturating_add(last / 8).clamp(256, REPLY_HINT_CAP)
}

impl<'a, V: SelectValue + 'a> KeyValue<'a, V> {
    pub const fn new(v: &'a V) -> KeyValue<'a, V> {
        KeyValue {
            val: ValueRef::Borrowed(v),
        }
    }

    pub fn get_first<'b>(&'a self, path: &'b str) -> RedisResult<ValueRef<'a, V>> {
        self.get_values(path)?
            .first()
            .cloned()
            .ok_or_else(err_invalid_path)
    }

    pub fn resp_serialize(&self, path: Path) -> RedisResult {
        let query = compile(path.get_path())?;
        // A projection (incl. a legacy path that normalizes to one, e.g. `a + 1` -> `$.a + 1`)
        // is computed: JSON.RESP is a value-returning read like JSON.GET/JSON.MGET.
        if query.is_projection() {
            return Ok(Self::projection_to_resp(calc_once_projection(
                query,
                self.val.as_ref(),
            )));
        }
        if path.is_legacy() {
            // Legacy paths address a single node (first match), not a nodelist.
            let v = calc_once(query, self.val.as_ref())
                .into_iter()
                .next()
                .ok_or_else(err_invalid_path)?;
            Ok(Self::resp_serialize_inner(v.as_ref()))
        } else {
            Ok(calc_once(query, self.val.as_ref())
                .into_iter()
                .map(|v| Self::resp_serialize_inner(v.as_ref()))
                .collect_vec()
                .into())
        }
    }

    fn resp_serialize_inner(v: &V) -> RedisValue {
        match v.get_type() {
            SelectValueType::Null => RedisValue::Null,

            SelectValueType::Bool => match v.get_bool() {
                Some(true) => RedisValue::SimpleString("true".to_string()),
                Some(false) => RedisValue::SimpleString("false".to_string()),
                None => RedisValue::Null,
            },

            SelectValueType::Long => v
                .get_long()
                .map(RedisValue::Integer)
                .unwrap_or(RedisValue::Null),

            SelectValueType::Double => v
                .get_double()
                .map(RedisValue::Float)
                .unwrap_or(RedisValue::Null),

            SelectValueType::String => v
                .get_str()
                .map(RedisValue::BulkString)
                .unwrap_or(RedisValue::Null),

            SelectValueType::Array => {
                let cap = v.len().map_or(1, |n| n + 1);
                let mut res = Vec::with_capacity(cap);
                res.push(RedisValue::SimpleStringStatic("["));
                if let Some(values) = v.values() {
                    values.for_each(|v| res.push(Self::resp_serialize_inner(v.as_ref())));
                }
                RedisValue::Array(res)
            }

            SelectValueType::Object => {
                let cap = v.len().map_or(1, |n| n + 1);
                let mut res = Vec::with_capacity(cap);
                res.push(RedisValue::SimpleStringStatic("{"));
                if let Some(items) = v.items() {
                    for (k, v) in items {
                        res.push(RedisValue::BulkString(k.to_string()));
                        res.push(Self::resp_serialize_inner(v.as_ref()));
                    }
                }
                RedisValue::Array(res)
            }
        }
    }

    pub fn get_values<'b>(&'a self, path: &'b str) -> RedisResult<Vec<ValueRef<'a, V>>> {
        let query = compile_readonly(path)?;
        Ok(calc_once(query, self.val.as_ref()))
    }

    /// Serialize a projection's computed values as a RESP3 array, matching JSONPath nodelist
    /// output. Each value is a `serde_json::Value` (itself a `SelectValue`), reusing the node
    /// serializer via `KeyValue::<Value>`. Usually one element; `keys()`/`~`/`append()` yield
    /// several.
    fn projection_to_resp3(values: Vec<Value>, format: &ReplyFormatOptions) -> RedisValue {
        values
            .iter()
            .map(|v| KeyValue::<Value>::value_to_resp3(v, format))
            .collect_vec()
            .into()
    }

    /// Serialize a projection's computed values as a JSON.RESP array.
    fn projection_to_resp(values: Vec<Value>) -> RedisValue {
        values
            .iter()
            .map(KeyValue::<Value>::resp_serialize_inner)
            .collect_vec()
            .into()
    }

    /// Serialize a projection's computed values as a JSON-string array (`[v…]` or `[]`).
    fn projection_to_string(
        values: Vec<Value>,
        format: &ReplyFormatOptions,
    ) -> RedisResult<String> {
        Self::serialize_object(&values, format)
    }

    pub fn serialize_object<O: Serialize>(
        o: &O,
        format: &ReplyFormatOptions,
    ) -> RedisResult<String> {
        // When using the default formatting, we can use serde_json's default serializer
        if format.no_formatting() {
            let mut out = Vec::with_capacity(reply_capacity_hint());
            serde_json::to_writer(&mut out, o)?;
            LAST_REPLY_LEN.with(|c| c.set(out.len()));
            // SAFETY: serde_json writes valid UTF-8 (the same reasoning as in
            // `serde_json::to_string`, which this replaces).
            Ok(unsafe { String::from_utf8_unchecked(out) })
        } else {
            let formatter = RedisJsonFormatter::new(format);
            let mut out = serde_json::Serializer::with_formatter(Vec::new(), formatter);
            o.serialize(&mut out)?;
            Ok(String::from_utf8(out.into_inner())?)
        }
    }

    fn read_results<const PATHS: bool>(
        &self,
        query: Query,
        legacy: bool,
    ) -> RedisResult<Option<Values<'_, V>>> {
        Ok(if PATHS {
            Some(Values::Computed(self.path_results(query)?))
        } else if query.is_projection() {
            Some(Values::Computed(calc_once_projection(
                query,
                self.val.as_ref(),
            )))
        } else {
            let results = calc_once(query, self.val.as_ref());
            if legacy {
                results.into_iter().next().map(Values::Single)
            } else {
                Some(Values::Multi(results))
            }
        })
    }

    fn results_to_resp3(results: Values<'_, V>, format: &ReplyFormatOptions) -> RedisValue {
        match results {
            Values::Single(value) => Self::value_to_resp3(value.as_ref(), format),
            Values::Multi(values) => Self::values_to_resp3(&values, format),
            Values::Computed(values) => Self::projection_to_resp3(values, format),
        }
    }

    fn to_json_multi<const PATHS: bool>(
        &self,
        paths: Vec<Path>,
        format: &ReplyFormatOptions,
        is_legacy: bool,
    ) -> RedisResult {
        // TODO: Creating a temp doc here duplicates memory usage. This can be very memory inefficient.
        // A better way would be to create a doc of references to the original doc but no current support
        // in serde_json. I'm going for this implementation anyway because serde_json isn't supposed to be
        // memory efficient and we're using it anyway. See https://github.com/serde-rs/json/issues/635.
        let mut missing_path = None;
        let path_len = paths.len();
        let temp_doc = paths.into_iter().try_fold(
            HashMap::with_capacity(path_len),
            |mut acc, path: Path| {
                // If we can't compile the path, we can't continue
                let query = compile(path.get_path())?;
                let value = self.read_results::<PATHS>(query, is_legacy)?;

                if value.is_none() && missing_path.is_none() {
                    missing_path = Some(path.get_original().to_string());
                }
                acc.insert(path.get_original(), value);
                Ok::<_, redis_module::RedisError>(acc)
            },
        )?;
        if missing_path.is_some() {
            return Err(err_invalid_path());
        }

        // If we're using RESP3, we need to convert the HashMap to a RedisValue::Map unless we're using the legacy format
        let res = if format.is_resp3_reply() {
            let map = temp_doc
                .into_iter()
                .map(|(k, v)| {
                    let key = RedisValueKey::String(k.to_string());
                    let value = v.map_or(RedisValue::Null, |results| {
                        Self::results_to_resp3(results, format)
                    });
                    (key, value)
                })
                .collect();
            RedisValue::Map(map)
        } else {
            Self::serialize_object(&temp_doc, format)?.into()
        };
        Ok(res)
    }

    fn to_resp3<const PATHS: bool>(
        &self,
        paths: Vec<Path>,
        format: &ReplyFormatOptions,
    ) -> RedisResult {
        let results = paths
            .into_iter()
            .map(|path: Path| self.to_resp3_path::<PATHS>(&path, format))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(RedisValue::Array(results))
    }

    pub fn to_resp3_path<const PATHS: bool>(
        &self,
        path: &Path,
        format: &ReplyFormatOptions,
    ) -> RedisResult {
        // Propagate a compile error (e.g. a malformed projection `$.a +`) rather than masking
        // it as an empty array, so RESP3 errors consistently with the RESP2 path.
        let q = compile(path.get_path())?;
        let results = self
            .read_results::<PATHS>(q, false)?
            .ok_or_else(err_invalid_path)?;
        Ok(Self::results_to_resp3(results, format))
    }

    fn to_json_single<const PATHS: bool>(
        &self,
        path: &str,
        format: &ReplyFormatOptions,
        is_legacy: bool,
    ) -> RedisResult {
        if !PATHS && path == "$" && format.no_formatting() {
            // JSONPath returns a one-element nodelist. Legacy GET returns the document.
            let mut out = Vec::with_capacity(reply_capacity_hint());
            if !is_legacy {
                out.push(b'[');
            }
            self.val.as_ref().write_compact_json(&mut out)?;
            if !is_legacy {
                out.push(b']');
            }
            LAST_REPLY_LEN.with(|c| c.set(out.len()));
            return Ok(RedisValue::StringBuffer(out));
        }
        let results = self
            .read_results::<PATHS>(compile(path)?, is_legacy)?
            .ok_or_else(err_invalid_path)?;
        Ok(Self::serialize_object(&results, format)?.into())
    }

    fn values_to_resp3(values: &[ValueRef<'_, V>], format: &ReplyFormatOptions) -> RedisValue {
        values
            .iter()
            .map(|v| Self::value_to_resp3(v.as_ref(), format))
            .collect_vec()
            .into()
    }

    pub fn value_to_resp3(value: &V, format: &ReplyFormatOptions) -> RedisValue {
        if format.format == ReplyFormat::EXPAND {
            match value.get_type() {
                SelectValueType::Null => RedisValue::Null,
                SelectValueType::Bool => value
                    .get_bool()
                    .map(RedisValue::Bool)
                    .unwrap_or(RedisValue::Null),
                SelectValueType::Long => value
                    .get_long()
                    .map(RedisValue::Integer)
                    .unwrap_or(RedisValue::Null),
                SelectValueType::Double => value
                    .get_double()
                    .map(RedisValue::Float)
                    .unwrap_or(RedisValue::Null),
                SelectValueType::String => value
                    .get_str()
                    .map(RedisValue::BulkString)
                    .unwrap_or(RedisValue::Null),
                SelectValueType::Array => RedisValue::Array(
                    value
                        .values()
                        .map(|vals| {
                            vals.map(|v| Self::value_to_resp3(v.as_ref(), format))
                                .collect()
                        })
                        .unwrap_or_default(),
                ),
                SelectValueType::Object => RedisValue::Map(
                    value
                        .items()
                        .map(|items| {
                            items
                                .map(|(k, v)| {
                                    (
                                        RedisValueKey::String(k.to_string()),
                                        Self::value_to_resp3(v.as_ref(), format),
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default(),
                ),
            }
        } else {
            match value.get_type() {
                SelectValueType::Null => RedisValue::Null,
                SelectValueType::Bool => value
                    .get_bool()
                    .map(RedisValue::Bool)
                    .unwrap_or(RedisValue::Null),
                SelectValueType::Long => value
                    .get_long()
                    .map(RedisValue::Integer)
                    .unwrap_or(RedisValue::Null),
                SelectValueType::Double => value
                    .get_double()
                    .map(RedisValue::Float)
                    .unwrap_or(RedisValue::Null),
                _ => Self::serialize_object(value, format)
                    .map(RedisValue::BulkString)
                    .unwrap_or(RedisValue::Null),
            }
        }
    }

    pub fn to_json<const PATHS: bool>(
        &self,
        paths: Vec<Path>,
        format: &ReplyFormatOptions,
    ) -> RedisResult {
        let is_legacy = !paths.iter().any(|p| !p.is_legacy());

        // If we're using RESP3, we need to reply with an array of values
        if format.is_resp3_reply() {
            self.to_resp3::<PATHS>(paths, format)
        } else if paths.len() > 1 {
            self.to_json_multi::<PATHS>(paths, format, is_legacy)
        } else {
            self.to_json_single::<PATHS>(paths[0].get_path(), format, is_legacy)
        }
    }

    /// Find existing targets matched by `query`, returned as `SetUpdateInfo` entries.
    /// This only selects targets; it does not modify the document or plan additions.
    ///
    /// Empty when nothing matches, and always empty for `NX`, which only ever
    /// adds. To include permitted additions, use [`Self::find_paths`].
    fn find_existing_targets(
        &self,
        query: Query,
        option: SetOptions,
        matches: Option<&mut Vec<PTracker>>,
    ) -> RedisResult<Vec<UpdateInfo<PTracker>>> {
        if query.is_projection() {
            return Err(err_projection_readonly());
        }
        if option == SetOptions::NotExists {
            return Ok(Vec::new());
        }
        let mut res = calc_once_with_paths(query, self.val.as_ref())
            .into_iter()
            .map(|matched| matched.path_tracker.unwrap())
            .collect::<Vec<_>>();
        if let Some(matches) = matches {
            matches.extend(res.iter().cloned());
        }
        if option != SetOptions::MergeExisting {
            prepare_typed_paths_for_updating(&mut res);
        }
        Ok(res
            .into_iter()
            .map(|v| UpdateInfo::SUI(SetUpdateInfo { path: v }))
            .collect())
    }

    /// Find existing updates or final-key additions without mutating the document.
    /// Used when auto-create is off, and for XX (existing targets only).
    pub(crate) fn find_paths(
        &self,
        query: Query,
        option: SetOptions,
    ) -> RedisResult<Vec<UpdateInfo>> {
        Ok(self
            .find_typed_paths(query, option, None)?
            .into_iter()
            .map(UpdateInfo::into_concrete)
            .collect())
    }

    pub(crate) fn find_typed_paths(
        &self,
        query: Query,
        option: SetOptions,
        mut matches: Option<&mut Vec<PTracker>>,
    ) -> RedisResult<Vec<UpdateInfo<PTracker>>> {
        let updates = self.find_existing_targets(query.clone(), option, matches.as_deref_mut())?;
        if option == SetOptions::AlreadyExists || !updates.is_empty() {
            return Ok(updates);
        }
        // Preserve final-key validation in dict_add, including typed-array parents.
        validate_legacy_creation_path(query.clone(), self.val.as_ref())?;
        let mut parent_query = query;
        Ok(if let Some(key) = parent_query.pop_last_object_key() {
            calc_once_with_paths(parent_query, self.val.as_ref())
                .into_iter()
                .map(|matched| {
                    let path = matched.path_tracker.unwrap();
                    if let Some(matches) = &mut matches {
                        let mut destination = path.clone();
                        destination.elements.push(PTrackerElement::Key(key.clone()));
                        matches.push(destination);
                    }
                    UpdateInfo::AUI(AddUpdateInfo {
                        path,
                        key: key.clone(),
                    })
                })
                .collect()
        } else {
            Vec::new()
        })
    }

    pub fn to_string_single(&self, path: &str, format: &ReplyFormatOptions) -> RedisResult<String> {
        let query = compile(path)?;
        // A projection (incl. a legacy path that normalizes to one, e.g. `a + 1` -> `$.a + 1`)
        // is computed: JSON.GET / JSON.MGET are value-returning reads. This mirrors the
        // multi-path branch, so single- and multi-path GET agree on the same expression.
        if query.is_projection() {
            return Self::projection_to_string(
                calc_once_projection(query, self.val.as_ref()),
                format,
            );
        }
        let result = calc_once(query, self.val.as_ref())
            .into_iter()
            .next()
            .ok_or_else(err_invalid_path)?;
        Self::serialize_object(&result, format)
    }

    pub fn to_string_multi(&self, path: &str, format: &ReplyFormatOptions) -> RedisResult<String> {
        let query = compile(path)?;
        if query.is_projection() {
            Self::projection_to_string(calc_once_projection(query, self.val.as_ref()), format)
        } else {
            Self::serialize_object(&calc_once(query, self.val.as_ref()), format)
        }
    }

    fn path_results(&self, query: Query) -> RedisResult<Vec<Value>> {
        if query.is_projection() {
            return Err(err_projection_readonly());
        }
        let mut paths = Vec::new();
        let _ = visit_once_with_paths(query, self.val.as_ref(), |matched| {
            // SAFETY: projections are rejected above; visit_once_with_paths enables
            // path tracking for every stored match, including the root.
            let tracker = matched
                .path_tracker
                .expect("stored match has a path tracker");
            paths.push(Value::String(Self::format_path(&tracker)));
            ControlFlow::<()>::Continue(())
        });
        Ok(paths)
    }

    /// JSON Pointer does not distinguish an object key "0" from an array index.
    /// Follow the document to produce the same normalized JSONPath as JSON.PATH.
    pub(crate) fn format_json_pointer(mut parent: &V, pointer: &str) -> String {
        let mut elements = Vec::new();
        for token in pointer.split('/').skip(1) {
            let (step, child) = match token.parse::<usize>() {
                Ok(index) if parent.is_array() => {
                    (PTrackerElement::Index(index), parent.get_index(index))
                }
                _ => {
                    let key = token.replace("~1", "/").replace("~0", "~");
                    let child = parent.get_key(&key);
                    (PTrackerElement::Key(key), child)
                }
            };
            elements.push(step);
            // Packed numbers are owned and cannot have children.
            let Some(ValueRef::Borrowed(value)) = child else {
                break;
            };
            parent = value;
        }
        Self::format_path(&PTracker { elements })
    }

    pub(crate) fn format_path(tracker: &PTracker) -> String {
        let capacity = 1 + tracker
            .elements
            .iter()
            .map(|element| match element {
                PTrackerElement::Key(key) => key.len() + 4,
                PTrackerElement::Index(_) => 22,
            })
            .sum::<usize>();
        let mut path_bytes = Vec::with_capacity(capacity);
        path_bytes.push(b'$');
        for element in &tracker.elements {
            path_bytes.push(b'[');
            match element {
                PTrackerElement::Key(key) => {
                    Self::write_normalized_name(&mut path_bytes, key);
                }
                PTrackerElement::Index(index) => {
                    write!(path_bytes, "{index}").expect("writing to a Vec cannot fail");
                }
            }
            path_bytes.push(b']');
        }
        String::from_utf8(path_bytes).expect("JSON path is UTF-8")
    }

    fn write_normalized_name(path_bytes: &mut Vec<u8>, key: &str) {
        // RFC 9535 §2.7: single quotes and only the required escapes.
        path_bytes.push(b'\'');
        for byte in key.bytes() {
            match byte {
                b'\'' => path_bytes.extend_from_slice(b"\\'"),
                b'\\' => path_bytes.extend_from_slice(b"\\\\"),
                b'\x08' => path_bytes.extend_from_slice(b"\\b"),
                b'\x0c' => path_bytes.extend_from_slice(b"\\f"),
                b'\n' => path_bytes.extend_from_slice(b"\\n"),
                b'\r' => path_bytes.extend_from_slice(b"\\r"),
                b'\t' => path_bytes.extend_from_slice(b"\\t"),
                0..=0x1f => {
                    write!(path_bytes, "\\u{byte:04x}").expect("writing to a Vec cannot fail")
                }
                _ => path_bytes.push(byte),
            }
        }
        path_bytes.push(b'\'');
    }

    pub fn get_type(&self, path: &str) -> RedisResult<String> {
        let first = self.get_first(path)?;
        let s = Self::value_name(first.as_ref());
        Ok(s.to_string())
    }

    pub fn value_name(value: &V) -> &str {
        match value.get_type() {
            SelectValueType::Null => "null",
            SelectValueType::Bool => "boolean",
            SelectValueType::Long => "integer",
            // For dealing with u64 values over i64::MAX, get_type() replies
            // that they are SelectValueType::Double to prevent panics from
            // incorrect casts. However when querying the type of such a value,
            // any response other than 'integer' is a breaking change
            SelectValueType::Double => match value.is_double() {
                Some(true) => "number",
                Some(false) => "integer",
                _ => unreachable!(),
            },
            SelectValueType::String => "string",
            SelectValueType::Array => "array",
            SelectValueType::Object => "object",
        }
    }

    pub fn str_len(&self, path: &str) -> RedisResult<usize> {
        let first = self.get_first(path)?;
        match first.get_type() {
            SelectValueType::String => Ok(first.get_str().ok_or_else(|| err_json("string"))?.len()),
            _ => Err(err_json("string")),
        }
    }

    pub fn obj_len(&self, path: &str) -> RedisResult<ObjectLen> {
        // Reject a legacy-normalized projection rather than swallowing it into `NoneExisting`
        // (nil); a projection has no node to size.
        if compile(path).is_ok_and(|q| q.is_projection()) {
            return Err(err_projection_readonly());
        }
        match self.get_first(path) {
            Ok(first) => match first.get_type() {
                SelectValueType::Object => first
                    .len()
                    .map(ObjectLen::Len)
                    .ok_or_else(|| err_json("object")),
                _ => Err(err_json("object")),
            },
            _ => Ok(ObjectLen::NoneExisting),
        }
    }

    pub fn arr_index(&self, path: &str, json_value: Value, start: i64, end: i64) -> RedisResult {
        let res = self
            .get_values(path)?
            .into_iter()
            .map(|value| {
                RedisValue::from(Self::arr_first_index_single(
                    value.as_ref(),
                    &json_value,
                    start,
                    end,
                ))
            })
            .collect_vec();
        Ok(res.into())
    }

    pub fn arr_index_legacy(
        &self,
        path: &str,
        json_value: Value,
        start: i64,
        end: i64,
    ) -> RedisResult {
        let arr = self.get_first(path)?;
        match Self::arr_first_index_single(arr.as_ref(), &json_value, start, end) {
            FoundIndex::NotArray => Err(err_json("array")),
            i => Ok(i.into()),
        }
    }

    /// Returns first array index of `v` in `arr`, or `NotFound` if not found in `arr`, or `NotArray` if `arr` is not an array
    fn arr_first_index_single(arr: &V, v: &Value, start: i64, end: i64) -> FoundIndex {
        if !arr.is_array() {
            return FoundIndex::NotArray;
        }

        let Some(len_u) = arr.len() else {
            return FoundIndex::NotArray;
        };
        let len = len_u as i64;
        if len == 0 {
            return FoundIndex::NotFound;
        }
        // end=0 means INFINITY to support backward with RedisJSON
        let (start, end) = normalize_arr_indices(start, end, len);

        if end < start {
            // don't search at all
            return FoundIndex::NotFound;
        }

        for index in start..end {
            let Some(value) = arr.get_index(index as usize) else {
                return FoundIndex::NotFound;
            };
            if is_equal(value.as_ref(), v) {
                return FoundIndex::Index(index);
            }
        }

        FoundIndex::NotFound
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_targets_reject_projections_for_every_set_option() {
        let doc = serde_json::json!({"a": 1});
        for option in [
            SetOptions::None,
            SetOptions::NotExists,
            SetOptions::AlreadyExists,
            SetOptions::MergeExisting,
        ] {
            let error = KeyValue::new(&doc)
                .find_existing_targets(compile("$.a + 1").unwrap(), option, None)
                .err()
                .expect("projections must be rejected even for NX");
            assert_eq!(error.to_string(), err_projection_readonly().to_string());
        }
    }
}
