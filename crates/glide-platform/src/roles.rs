//! Normalisation of OS accessibility roles to glide-core's lowercase roles.

/// Map a macOS `AXRole` (+ optional `AXSubrole`) to a glide-core role name.
///
/// Known roles map to the vocabulary used by `UiElement::is_interactive`;
/// unknown ones are lower-cased with the `AX` prefix removed
/// (`AXSplitGroup` → `splitgroup`).
pub fn normalize_role(role: &str, subrole: Option<&str>) -> String {
    // Subroles refine a few generic roles.
    match subrole {
        Some("AXSearchField") => return "searchfield".into(),
        Some("AXSwitch") => return "switch".into(),
        Some("AXTabButton") => return "tab".into(),
        Some("AXSecureTextField") => return "textfield".into(),
        // Of a web page.
        Some("AXApplicationDialog" | "AXApplicationAlertDialog") => return "dialog".into(),
        _ => {}
    }
    let known = match role {
        "AXButton" => "button",
        "AXTextField" => "textfield",
        "AXTextArea" => "textarea",
        "AXSearchField" => "searchfield",
        "AXSecureTextField" => "textfield",
        "AXLink" => "link",
        "AXCheckBox" => "checkbox",
        "AXRadioButton" => "radio",
        "AXMenuItem" => "menuitem",
        "AXMenuBarItem" => "menubaritem",
        "AXMenuButton" => "button",
        "AXPopUpButton" => "popupbutton",
        "AXComboBox" => "combobox",
        "AXSlider" => "slider",
        "AXIncrementor" | "AXStepper" => "stepper",
        "AXCell" => "cell",
        "AXRow" => "row",
        "AXOutlineRow" => "row",
        "AXImage" => "image",
        "AXStaticText" => "text",
        "AXHeading" => "heading",
        "AXGroup" => "group",
        "AXWindow" => "window",
        "AXSheet" => "sheet",
        "AXWebArea" => "webarea",
        "AXDisclosureTriangle" => "disclosure",
        "AXTabGroup" => "tabgroup",
        "AXList" => "list",
        "AXTable" => "table",
        "AXOutline" => "outline",
        "AXToolbar" => "toolbar",
        "AXScrollArea" => "scrollarea",
        "AXScrollBar" => "scrollbar",
        "AXApplication" => "application",
        _ => "",
    };
    if !known.is_empty() {
        return known.into();
    }
    let stripped = role.strip_prefix("AX").unwrap_or(role);
    if stripped.is_empty() {
        "unknown".into()
    } else {
        stripped.to_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_roles() {
        let cases = [
            ("AXButton", None, "button"),
            ("AXTextField", None, "textfield"),
            ("AXTextField", Some("AXSearchField"), "searchfield"),
            ("AXTextField", Some("AXSecureTextField"), "textfield"),
            ("AXTextArea", None, "textarea"),
            ("AXLink", None, "link"),
            ("AXCheckBox", None, "checkbox"),
            ("AXCheckBox", Some("AXSwitch"), "switch"),
            ("AXRadioButton", None, "radio"),
            ("AXRadioButton", Some("AXTabButton"), "tab"),
            ("AXMenuItem", None, "menuitem"),
            ("AXMenuBarItem", None, "menubaritem"),
            ("AXPopUpButton", None, "popupbutton"),
            ("AXComboBox", None, "combobox"),
            ("AXSlider", None, "slider"),
            ("AXCell", None, "cell"),
            ("AXRow", None, "row"),
            ("AXImage", None, "image"),
            ("AXStaticText", None, "text"),
            ("AXGroup", None, "group"),
            ("AXWindow", Some("AXStandardWindow"), "window"),
            ("AXWebArea", None, "webarea"),
            ("AXDisclosureTriangle", None, "disclosure"),
        ];
        for (role, sub, want) in cases {
            assert_eq!(normalize_role(role, sub), want, "{role} / {sub:?}");
        }
    }

    #[test]
    fn unknown_roles() {
        assert_eq!(normalize_role("AXSplitGroup", None), "splitgroup");
        assert_eq!(normalize_role("AXLevelIndicator", None), "levelindicator");
        assert_eq!(normalize_role("Custom", None), "custom");
        assert_eq!(normalize_role("AX", None), "unknown");
        assert_eq!(normalize_role("", None), "unknown");
    }
}
