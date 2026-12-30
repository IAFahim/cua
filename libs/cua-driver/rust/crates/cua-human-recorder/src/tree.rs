// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The stored form of an accessibility tree and of the control under a
//! click, and the rule for which values may be kept.
//!
//! Field names follow the driver's `UiaNode`, so a stored tree reads like
//! what `get_window_state` returns to an agent.

use serde::Serialize;

/// UI Automation control type ids (`UIA_ButtonControlTypeId` = 50000 ...),
/// named as the driver names them.
pub fn control_type_name(id: i32) -> &'static str {
    const NAMES: [&str; 41] = [
        "Button",
        "Calendar",
        "CheckBox",
        "ComboBox",
        "Edit",
        "Hyperlink",
        "Image",
        "ListItem",
        "List",
        "Menu",
        "MenuBar",
        "MenuItem",
        "ProgressBar",
        "RadioButton",
        "ScrollBar",
        "Slider",
        "Spinner",
        "StatusBar",
        "Tab",
        "TabItem",
        "Text",
        "ToolBar",
        "ToolTip",
        "Tree",
        "TreeItem",
        "Custom",
        "Group",
        "Thumb",
        "DataGrid",
        "DataItem",
        "Document",
        "SplitButton",
        "Window",
        "Pane",
        "Header",
        "HeaderItem",
        "Table",
        "TitleBar",
        "Separator",
        "SemanticZoom",
        "AppBar",
    ];
    usize::try_from(id - 50000)
        .ok()
        .and_then(|i| NAMES.get(i).copied())
        .unwrap_or("Unknown")
}

/// Controls whose value is what the person typed.
pub fn holds_typed_text(control_type: &str) -> bool {
    matches!(control_type, "Edit" | "Document" | "ComboBox" | "Custom")
}

/// Whether a control's value may be stored.
pub fn keep_value(control_type: &str, is_password: Option<bool>, keep_text: bool) -> bool {
    if is_password == Some(true) {
        return false;
    }
    keep_text || !holds_typed_text(control_type)
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Node {
    pub element_index: Option<usize>,
    pub parent_element_index: Option<usize>,
    pub depth: usize,
    pub control_type: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub automation_id: Option<String>,
    pub help_text: Option<String>,
    pub actions: Vec<String>,
    pub enabled: Option<bool>,
    pub selected: Option<bool>,
    pub is_password: Option<bool>,
    /// `[left, top, right, bottom]` in physical screen pixels.
    pub rect: Option<[i32; 4]>,
    pub in_web_content: bool,
}

/// Drop values that must not be kept, then render the tree as JSON with an
/// indented outline for reading.
pub fn tree_json(
    mut nodes: Vec<Node>,
    complete: bool,
    keep_text: bool,
    window: serde_json::Value,
) -> String {
    for node in &mut nodes {
        if !keep_value(&node.control_type, node.is_password, keep_text) {
            node.value = None;
        }
    }
    let outline: Vec<String> = nodes
        .iter()
        .map(|n| {
            let mut line = format!("{}- ", "  ".repeat(n.depth));
            if let Some(i) = n.element_index {
                line.push_str(&format!("[{i}] "));
            }
            line.push_str(&n.control_type);
            if let Some(name) = n.name.as_deref().filter(|s| !s.is_empty()) {
                line.push_str(&format!(" \"{name}\""));
            }
            if let Some(value) = n.value.as_deref().filter(|s| !s.is_empty()) {
                line.push_str(&format!(" = \"{value}\""));
            }
            line
        })
        .collect();
    serde_json::json!({
        "window": window,
        "complete": complete,
        "values_kept": if keep_text { "all but passwords" } else { "none typed" },
        "outline": outline.join("\n"),
        "nodes": nodes,
    })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(control_type: &str, value: &str, depth: usize) -> Node {
        Node {
            element_index: Some(depth),
            parent_element_index: None,
            depth,
            control_type: control_type.into(),
            name: Some(control_type.to_lowercase()),
            value: Some(value.into()),
            automation_id: None,
            help_text: None,
            actions: vec![],
            enabled: Some(true),
            selected: None,
            is_password: None,
            rect: Some([0, 0, 10, 10]),
            in_web_content: false,
        }
    }

    #[test]
    fn control_types_are_named_like_the_driver() {
        assert_eq!(control_type_name(50000), "Button");
        assert_eq!(control_type_name(50004), "Edit");
        assert_eq!(control_type_name(50040), "AppBar");
        assert_eq!(control_type_name(49999), "Unknown");
        assert_eq!(control_type_name(50041), "Unknown");
    }

    #[test]
    fn typed_values_are_dropped_unless_kept_and_passwords_always() {
        let mut password = node("Edit", "hunter2", 2);
        password.is_password = Some(true);
        let nodes = vec![
            node("Window", "", 0),
            node("Edit", "my draft", 1),
            password,
            node("Slider", "40", 1),
        ];
        let hidden = tree_json(nodes.clone(), true, false, serde_json::Value::Null);
        assert!(!hidden.contains("my draft") && !hidden.contains("hunter2"));
        assert!(hidden.contains("\"40\""));
        let kept = tree_json(nodes, true, true, serde_json::Value::Null);
        assert!(kept.contains("my draft") && !kept.contains("hunter2"));
        assert!(kept.contains("  - [1] Edit \\\"edit\\\" = \\\"my draft\\\""));
    }
}
