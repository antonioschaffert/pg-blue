//! The observed structure of a json/jsonb column, built by sampling rows.
//! Drives key completion after `->` / `->>`.

use std::collections::BTreeMap;

use serde_json::Value;

/// Rows sampled per column.
pub const SAMPLE_ROWS: usize = 200;
const MAX_DEPTH: usize = 8;
const MAX_KEYS: usize = 256;
const MAX_ARRAY_ITEMS: usize = 20;

const OBJECT: u8 = 1;
const ARRAY: u8 = 2;
const STRING: u8 = 4;
const NUMBER: u8 = 8;
const BOOLEAN: u8 = 16;
const NULL: u8 = 32;

/// Merged shape of every value seen at one JSON path.
#[derive(Default, Clone, Debug)]
pub struct JsonShape {
    /// Values observed at this path.
    pub seen: u32,
    /// How many of them were objects (the denominator for key presence).
    pub objects: u32,
    types: u8,
    pub keys: BTreeMap<String, JsonShape>,
    /// Merged shape of array elements.
    pub items: Option<Box<JsonShape>>,
}

impl JsonShape {
    pub fn add(&mut self, v: &Value) {
        self.add_at(v, 0);
    }

    fn add_at(&mut self, v: &Value, depth: usize) {
        self.seen += 1;
        self.types |= match v {
            Value::Object(_) => OBJECT,
            Value::Array(_) => ARRAY,
            Value::String(_) => STRING,
            Value::Number(_) => NUMBER,
            Value::Bool(_) => BOOLEAN,
            Value::Null => NULL,
        };
        if depth >= MAX_DEPTH {
            return;
        }
        match v {
            Value::Object(map) => {
                self.objects += 1;
                for (k, child) in map {
                    if !self.keys.contains_key(k) && self.keys.len() >= MAX_KEYS {
                        continue;
                    }
                    self.keys.entry(k.clone()).or_default().add_at(child, depth + 1);
                }
            }
            Value::Array(items) => {
                let shape = self.items.get_or_insert_with(Default::default);
                for item in items.iter().take(MAX_ARRAY_ITEMS) {
                    shape.add_at(item, depth + 1);
                }
            }
            _ => {}
        }
    }

    /// e.g. `object`, `string | null`, `array of object`.
    pub fn type_label(&self) -> String {
        let names = [
            (OBJECT, "object"),
            (ARRAY, "array"),
            (STRING, "string"),
            (NUMBER, "number"),
            (BOOLEAN, "boolean"),
            (NULL, "null"),
        ];
        names
            .iter()
            .filter(|(bit, _)| self.types & bit != 0)
            .map(|(bit, name)| match (*bit, &self.items) {
                (ARRAY, Some(items)) if items.types != 0 => format!("array of {}", items.type_label()),
                _ => name.to_string(),
            })
            .collect::<Vec<_>>()
            .join(" | ")
    }

    /// Only string values (and nulls) were seen here.
    pub fn is_string(&self) -> bool {
        self.types & STRING != 0 && self.types & !(STRING | NULL) == 0
    }

    /// Fraction (0..=1) of parent objects that contain `key`.
    pub fn presence(&self, key: &str) -> f32 {
        match self.keys.get(key) {
            Some(child) if self.objects > 0 => child.seen as f32 / self.objects as f32,
            _ => 0.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(docs: &[&str]) -> JsonShape {
        let mut s = JsonShape::default();
        for d in docs {
            s.add(&serde_json::from_str(d).unwrap());
        }
        s
    }

    #[test]
    fn merges_nested_objects_and_arrays() {
        let s = shape(&[
            r#"{"color":"red","dims":{"w":1},"variants":[{"size":"S"}]}"#,
            r#"{"color":null,"dims":{"w":2,"h":3}}"#,
        ]);
        assert_eq!(s.keys["color"].type_label(), "string | null");
        assert_eq!(s.presence("variants"), 0.5);
        assert_eq!(s.keys["dims"].presence("h"), 0.5);
        assert_eq!(s.keys["variants"].type_label(), "array of object");
        let item = s.keys["variants"].items.as_ref().unwrap();
        assert!(item.keys.contains_key("size"));
    }
}
