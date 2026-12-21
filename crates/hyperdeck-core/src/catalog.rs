use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::LazyLock;

pub const COLS: i32 = 12;
pub const ROWS: i32 = 6;
pub const MAX_ROWS: i32 = 18;
pub const UPRIGHT_COLS: i32 = 6;
pub const UPRIGHT_ROWS: i32 = 12;

pub const WIDGETS_JSON: &str = include_str!("../assets/widgets.json");
pub const TEMPLATES_JSON: &str = include_str!("../assets/templates.json");

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct TemplateWidgetDef {
    #[serde(rename = "type")]
    pub widget_type: String,
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub options: Option<HashMap<String, Value>>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct TemplateDef {
    pub id: String,
    pub title: String,
    pub icon: String,
    pub desc: String,
    pub widgets: Vec<TemplateWidgetDef>,
}

static TEMPLATES: LazyLock<Vec<TemplateDef>> = LazyLock::new(|| {
    serde_json::from_str(TEMPLATES_JSON).expect("embedded templates.json must be valid")
});

static WIDGET_SIZES: LazyLock<HashMap<String, (i32, i32)>> = LazyLock::new(|| {
    let arr: Vec<Value> =
        serde_json::from_str(WIDGETS_JSON).expect("embedded widgets.json must be valid");
    arr.into_iter()
        .filter_map(|w| {
            let t = w.get("type")?.as_str()?.to_string();
            let min_w = w.get("minW")?.as_i64()? as i32;
            let min_h = w.get("minH")?.as_i64()? as i32;
            Some((t, (min_w, min_h)))
        })
        .collect()
});

pub fn is_widget(widget_type: &str) -> bool {
    WIDGET_SIZES.contains_key(widget_type)
}

pub fn min_size(widget_type: &str) -> (i32, i32) {
    WIDGET_SIZES.get(widget_type).copied().unwrap_or((1, 1))
}

pub fn templates() -> &'static [TemplateDef] {
    &TEMPLATES
}

pub fn template(id: Option<&str>) -> Option<&'static TemplateDef> {
    let id = id?;
    TEMPLATES.iter().find(|t| t.id == id)
}

pub fn catalog_json() -> String {
    format!(
        "{{\"cols\":{},\"rows\":{},\"maxRows\":{},\"widgets\":{},\"templates\":{}}}",
        COLS, ROWS, MAX_ROWS, WIDGETS_JSON, TEMPLATES_JSON
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_catalog_loads() {
        assert!(is_widget("clock"));
        assert!(is_widget("discord"));
        assert!(is_widget("discord-bar"));
        assert!(is_widget("app-dock"));
        assert!(is_widget("openclaw-voice"));
        assert!(is_widget("smart-light"));
        assert!(!is_widget("mac-dock"));
        assert_eq!(min_size("clock"), (2, 1));
        assert_eq!(min_size("smart-light"), (1, 1));
        assert!(template(Some("home")).is_some());
        assert!(template(Some("openclaw")).is_some());
    }
}
