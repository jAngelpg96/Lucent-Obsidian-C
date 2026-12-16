//! The widgets' data hub (DataHub.ts): the latest payload of every core event and poll, as JSON, keyed by topic.
//! The same payloads the WebView dock receives, so a widget reads the fields its TypeScript twin reads.

use std::collections::{HashMap, VecDeque};

use serde_json::Value;

/// Telemetry samples kept (the system monitor's last minute).
pub const HISTORY: usize = 60;

static NULL: Value = Value::Null;

#[derive(Default, Debug, Clone)]
pub struct Data {
    values: HashMap<String, Value>,
    pub telemetry: VecDeque<Value>,
}

impl Data {
    /// A core event or a poll result. False when it changed nothing (no redraw needed).
    pub fn apply(&mut self, topic: &str, mut v: Value) -> bool {
        match topic {
            "telemetry:sample" => {
                if self.telemetry.len() == HISTORY {
                    self.telemetry.pop_front();
                }
                self.telemetry.push_back(v);
                true
            }
            "provider:update" => {
                let Some(id) = v.get("id").and_then(Value::as_str).map(str::to_string) else { return false };
                self.put(format!("provider:{id}"), v)
            }
            "media:state" | "spotify:state" => {
                // An unchanged cover is left out of the event (`coverKept`): keep the one we have.
                if v.get("coverKept").and_then(Value::as_bool) == Some(true) {
                    if let Some(old) = self.values.get(topic).and_then(|o| o.get("thumbnail")).cloned() {
                        v["thumbnail"] = old;
                    }
                }
                self.put(topic.to_string(), v)
            }
            // The playlists again, now with their pictures.
            "spotify:covers" => {
                let Some(mut web) = self.values.get("spotify:web").cloned().filter(Value::is_object) else { return false };
                web["playlists"] = v;
                self.put("spotify:web".into(), web)
            }
            _ => self.put(topic.to_string(), v),
        }
    }

    fn put(&mut self, key: String, v: Value) -> bool {
        if self.values.get(&key) == Some(&v) {
            return false;
        }
        self.values.insert(key, v);
        true
    }

    pub fn get(&self, topic: &str) -> &Value {
        self.values.get(topic).unwrap_or(&NULL)
    }

    pub fn sample(&self) -> Option<&Value> {
        self.telemetry.back()
    }

    /// A provider's `data` once it has some (`status` = ok / simulated), else its result (for errors / unconfigured).
    pub fn provider(&self, id: &str) -> &Value {
        self.values.get(&format!("provider:{id}")).unwrap_or(&NULL)
    }

    /// One field across the telemetry history (None values skipped), as f32.
    pub fn series(&self, key: &str) -> Vec<f32> {
        self.telemetry.iter().filter_map(|s| s.get(key)?.as_f64()).map(|v| v as f32).collect()
    }
}

pub fn num(v: &Value, key: &str) -> Option<f64> {
    v.get(key)?.as_f64()
}

pub fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

pub fn flag(v: &Value, key: &str) -> bool {
    v.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub fn list<'a>(v: &'a Value, key: &str) -> &'a [Value] {
    v.get(key).and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn events_replace_and_media_keeps_its_cover() {
        let mut d = Data::default();
        assert!(d.apply("audio:state", json!({"volume": 30})));
        assert!(!d.apply("audio:state", json!({"volume": 30})), "same payload: no redraw");
        d.apply("media:state", json!({"title": "a", "thumbnail": "data:x", "coverKept": false}));
        d.apply("media:state", json!({"title": "b", "thumbnail": null, "coverKept": true}));
        assert_eq!(text(d.get("media:state"), "thumbnail"), "data:x");
        d.apply("provider:update", json!({"id": "weather", "status": "ok", "data": {"temp": 4}}));
        assert_eq!(d.provider("weather")["data"]["temp"], 4);
        for i in 0..70 {
            d.apply("telemetry:sample", json!({"cpuPercent": i}));
        }
        assert_eq!(d.telemetry.len(), HISTORY);
        assert_eq!(d.series("cpuPercent").last(), Some(&69.0));
    }
}
