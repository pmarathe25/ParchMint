//! Framework-neutral UI tokens and symbolic SVG icons.

mod tokens;

pub use tokens::{DesignToken, REQUIRED_SEMANTIC_ROLES, TOKENS};

/// Returns a checked-in production token record by semantic role.
pub fn production_token(name: &str) -> Option<&'static DesignToken> {
    TOKENS.iter().find(|token| token.name == name)
}

/// Returns a checked-in, source-authored SVG by its semantic product name.
///
/// These vectors are framework-neutral and use `currentColor`, so renderers
/// select their color from the active semantic text role instead of carrying
/// appearance-specific assets.
pub fn production_icon_svg(name: &str) -> Option<&'static str> {
    match name {
        "assistant-conversations" => Some(EDITOR_COMMENT_ICON_SVG),
        "add-note" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M13 21H5a1 1 0 0 1-1-1V4a1 1 0 0 1 1-1h9l4 4v5M14 3v4h4M8 10h6M8 14h3M8 18h3M19 15v6M16 18h6"/></svg>"#,
        ),
        "more" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor"><circle cx="5" cy="12" r="1.8"/><circle cx="12" cy="12" r="1.8"/><circle cx="19" cy="12" r="1.8"/></svg>"#,
        ),
        "add" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round"><path d="M12 5v14M5 12h14"/></svg>"#,
        ),
        "refresh" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M20 5v5h-5M20 10a8 8 0 1 0-1 7"/></svg>"#,
        ),
        "copy" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="8.5" y="7.5" width="11.5" height="13" rx="2"/><path d="M15.5 3.5H6a2 2 0 0 0-2 2v10a2 2 0 0 0 2 2"/></svg>"#,
        ),
        "assistant-send" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 19V5M5 12l7-7 7 7"/></svg>"#,
        ),
        "assistant-stop" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="currentColor"><rect x="6" y="6" width="12" height="12" rx="2"/></svg>"#,
        ),
        "format-align-left" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"><path d="M3 4h18M3 8h11M3 12h18M3 16h11M3 20h18"/></svg>"#,
        ),
        "format-align-center" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"><path d="M3 4h18M7 8h10M3 12h18M7 16h10M3 20h18"/></svg>"#,
        ),
        "format-align-right" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"><path d="M3 4h18M10 8h11M3 12h18M10 16h11M3 20h18"/></svg>"#,
        ),
        "format-align-justify" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"><path d="M3 4h18M3 8h18M3 12h18M3 16h18M3 20h18"/></svg>"#,
        ),
        "format-line-spacing" => Some(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"><path d="M5 3v18M2 6l3-3 3 3M2 18l3 3 3-3M12 5h10M12 12h10M12 19h10"/></svg>"#,
        ),
        "launcher-project" => Some(LAUNCHER_PROJECT_ICON_SVG),
        "launcher-last-opened" => Some(LAUNCHER_LAST_OPENED_ICON_SVG),
        "workspace-project" => Some(WORKSPACE_PROJECT_ICON_SVG),
        "workspace-editor" => Some(WORKSPACE_EDITOR_ICON_SVG),
        "workspace-cards" => Some(WORKSPACE_CARDS_ICON_SVG),
        "workspace-history" => Some(WORKSPACE_HISTORY_ICON_SVG),
        "workspace-deleted" => Some(WORKSPACE_DELETED_ICON_SVG),
        "workspace-export" => Some(WORKSPACE_EXPORT_ICON_SVG),
        "workspace-settings" => Some(WORKSPACE_SETTINGS_ICON_SVG),
        "workspace-search" => Some(WORKSPACE_SEARCH_ICON_SVG),
        "chevron-down" => Some(CHEVRON_DOWN_ICON_SVG),
        "chevron-right" => Some(CHEVRON_RIGHT_ICON_SVG),
        "editor-split" => Some(EDITOR_SPLIT_ICON_SVG),
        "explorer-pane" => Some(EXPLORER_PANE_ICON_SVG),
        "inspector-pane" => Some(INSPECTOR_PANE_ICON_SVG),
        "editor-comment" => Some(EDITOR_COMMENT_ICON_SVG),
        "workspace-focus" => Some(WORKSPACE_FOCUS_ICON_SVG),
        "workspace-restore-layout" => Some(WORKSPACE_RESTORE_LAYOUT_ICON_SVG),
        "explorer-folder-closed" => Some(EXPLORER_FOLDER_CLOSED_ICON_SVG),
        "explorer-folder-open" => Some(EXPLORER_FOLDER_OPEN_ICON_SVG),
        "format-bulleted-list" => Some(FORMAT_BULLETED_LIST_ICON_SVG),
        "format-numbered-list" => Some(FORMAT_NUMBERED_LIST_ICON_SVG),
        "format-block-quote" => Some(FORMAT_BLOCK_QUOTE_ICON_SVG),
        "format-link" => Some(FORMAT_LINK_ICON_SVG),
        "format-page-break" => Some(FORMAT_PAGE_BREAK_ICON_SVG),
        _ => None,
    }
}

/// Semantic names for the checked-in product vector catalog.
pub const PRODUCTION_ICON_NAMES: &[&str] = &[
    "assistant-conversations",
    "add-note",
    "more",
    "add",
    "refresh",
    "copy",
    "assistant-send",
    "assistant-stop",
    "launcher-project",
    "launcher-last-opened",
    "workspace-project",
    "workspace-editor",
    "workspace-cards",
    "workspace-history",
    "workspace-deleted",
    "workspace-export",
    "workspace-settings",
    "workspace-search",
    "chevron-down",
    "chevron-right",
    "editor-split",
    "explorer-pane",
    "inspector-pane",
    "editor-comment",
    "workspace-focus",
    "workspace-restore-layout",
    "explorer-folder-closed",
    "explorer-folder-open",
    "format-bulleted-list",
    "format-numbered-list",
    "format-block-quote",
    "format-link",
    "format-page-break",
    "format-align-left",
    "format-align-center",
    "format-align-right",
    "format-align-justify",
    "format-line-spacing",
];

/// The 20 px project-folder vector used by launcher recent-project cards.
///
/// The path is the component geometry, normalized to its
/// 20 px component bounds.
pub const LAUNCHER_PROJECT_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" d="M8.333496 3.333496H3.333496C2.416504 3.333496 1.666504 4.083496 1.666504 5V15C1.666504 15.916504 2.416504 16.666504 3.333496 16.666504H16.666504C17.583496 16.666504 18.333496 15.916504 18.333496 15V6.666504C18.333496 5.75 17.583496 5 16.666504 5H10L8.333496 3.333496ZM16.666504 15H3.333496V5H7.641602L9.308105 6.666504H16.666504V15Z"/></svg>"#;

/// The 14 px last-opened clock vector used by launcher recent-project cards.
///
/// The path is the component geometry, normalized to its
/// 14 px component bounds.
pub const LAUNCHER_LAST_OPENED_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 14 14"><path fill="currentColor" d="M6.994141 1.166504C3.773438 1.169922 1.164551 3.783203 1.166504 7.003906C1.168945 10.224609 3.78125 12.834473 7.001953 12.833496C10.222656 12.832031 12.833496 10.220703 12.833496 7C12.833496 5.45166 12.217773 3.967285 11.122559 2.873047C10.027344 1.778809 8.54248 1.165039 6.994141 1.166504ZM7 11.666504C4.422852 11.666504 2.333496 9.577148 2.333496 7C2.333496 4.422852 4.422852 2.333496 7 2.333496C9.577148 2.333496 11.666504 4.422852 11.666504 7C11.666504 9.577148 9.577148 11.666504 7 11.666504ZM7.291504 4.083496H6.416504V7.583496L9.479004 9.420898L9.916504 8.703125L7.291504 7.145996Z"/></svg>"#;

/// The 20 px Project vector for the `WorkspaceTopBar` component.
pub const WORKSPACE_PROJECT_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" transform="translate(-7492 -303)" d="M7497.0,304.6666564941406L7503.66650390625,304.6666564941406L7507.0,308.0L7507.0,321.3333435058594L7497.0,321.3333435058594L7497.0,304.6666564941406ZM7502.83349609375,306.3333435058594L7498.66650390625,306.3333435058594L7498.66650390625,319.6666564941406L7505.33349609375,319.6666564941406L7505.33349609375,308.8333435058594L7502.83349609375,308.8333435058594L7502.83349609375,306.3333435058594ZM7500.33349609375,312.1666564941406L7503.66650390625,312.1666564941406L7503.66650390625,313.8333435058594L7500.33349609375,313.8333435058594L7500.33349609375,312.1666564941406ZM7500.33349609375,315.5L7503.66650390625,315.5L7503.66650390625,317.1666564941406L7500.33349609375,317.1666564941406L7500.33349609375,315.5Z"/></svg>"#;

/// The 20 px Editor vector for the `WorkspaceTopBar` component.
pub const WORKSPACE_EDITOR_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" transform="translate(-7723 -303)" d="M7725.5,317.375L7725.5,320.5L7728.625,320.5L7737.841796875,311.2833251953125L7734.716796875,308.1583251953125L7725.5,317.375ZM7740.25830078125,308.8666687011719C7740.58154296875,308.5416259765625,7740.58154296875,308.0166931152344,7740.25830078125,307.6916809082031L7738.30810546875,305.7416687011719C7737.9833984375,305.4185791015625,7737.45849609375,305.4185791015625,7737.13330078125,305.7416687011719L7735.6083984375,307.26666259765625L7738.7333984375,310.39166259765625L7740.25830078125,308.8666687011719Z"/></svg>"#;

/// The 20 px Cards vector for the `WorkspaceTopBar` component.
pub const WORKSPACE_CARDS_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" transform="translate(-7765 -303)" d="M7767.5,305.5L7774.16650390625,305.5L7774.16650390625,312.1666564941406L7767.5,312.1666564941406L7767.5,305.5M7775.83349609375,305.5L7782.5,305.5L7782.5,312.1666564941406L7775.83349609375,312.1666564941406L7775.83349609375,305.5M7767.5,313.8333435058594L7774.16650390625,313.8333435058594L7774.16650390625,320.5L7767.5,320.5L7767.5,313.8333435058594M7775.83349609375,313.8333435058594L7782.5,313.8333435058594L7782.5,320.5L7775.83349609375,320.5L7775.83349609375,313.8333435058594Z"/></svg>"#;

/// The 20 px History vector for the `WorkspaceTopBar` component.
pub const WORKSPACE_HISTORY_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" transform="translate(-7807 -303)" d="M7817.83349609375,305.5C7814.01171875,305.49755859375,7810.7998046875,308.36883544921875,7810.375,312.1666564941406L7807.83349609375,312.1666564941406L7811.16650390625,315.5L7814.5,312.1666564941406L7812.0498046875,312.1666564941406C7812.39892578125,309.4822998046875,7814.548828125,307.3907470703125,7817.24169921875,307.11566162109375C7819.9345703125,306.8405456542969,7822.46337890625,308.4542236328125,7823.34765625,311.0125732421875C7824.232421875,313.5709228515625,7823.24072265625,316.40167236328125,7820.953125,317.84869384765625C7818.6650390625,319.2957458496094,7815.6826171875,318.97882080078125,7813.75,317.0833435058594L7812.56689453125,318.26666259765625C7814.96142578125,320.6942138671875,7818.6923828125,321.2008361816406,7821.6474609375,319.499755859375C7824.6025390625,317.7987060546875,7826.03857421875,314.31817626953125,7825.14208984375,311.0281982421875C7824.24609375,307.73822021484375,7821.2431640625,305.4669494628906,7817.83349609375,305.5ZM7817.0,309.6666564941406L7817.0,313.8333435058594L7820.54150390625,315.9333190917969L7821.16650390625,314.8666687011719L7818.25,313.1333312988281L7818.25,309.6666564941406L7817.0,309.6666564941406Z"/></svg>"#;

/// The 20 px Recently Deleted vector for the `WorkspaceTopBar` component.
pub const WORKSPACE_DELETED_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" transform="translate(-7849 -303)" d="M7854.0,318.8333435058594C7854.0,319.75,7854.75,320.5,7855.66650390625,320.5L7862.33349609375,320.5C7863.25,320.5,7864.0,319.75,7864.0,318.8333435058594L7864.0,308.8333435058594L7854.0,308.8333435058594L7854.0,318.8333435058594ZM7855.66650390625,310.5L7862.33349609375,310.5L7862.33349609375,318.8333435058594L7855.66650390625,318.8333435058594L7855.66650390625,310.5ZM7861.91650390625,306.3333435058594L7861.08349609375,305.5L7856.91650390625,305.5L7856.08349609375,306.3333435058594L7853.16650390625,306.3333435058594L7853.16650390625,308.0L7864.83349609375,308.0L7864.83349609375,306.3333435058594Z"/></svg>"#;

/// The 20 px Export vector for the `WorkspaceTopBar` component.
pub const WORKSPACE_EXPORT_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" transform="translate(-7891 -303)" d="M7900.16650390625,305.5L7901.83349609375,305.5L7901.83349609375,313.8333435058594L7904.75,310.9166564941406L7905.93310546875,312.1000061035156L7901.0,317.0333251953125L7896.06689453125,312.1000061035156L7897.25,310.9166564941406L7900.16650390625,313.8333435058594L7900.16650390625,305.5ZM7894.33349609375,318.8333435058594L7907.66650390625,318.8333435058594L7907.66650390625,320.5L7894.33349609375,320.5L7894.33349609375,318.8333435058594Z"/></svg>"#;

/// The 20 px Settings vector for the `WorkspaceTopBar` component.
pub const WORKSPACE_SETTINGS_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" transform="translate(-7933 -303)" d="M7949.19189453125,313.8166809082031C7949.22509765625,313.54998779296875,7949.25,313.2749938964844,7949.25,313.0C7949.25,312.7250061035156,7949.22509765625,312.45001220703125,7949.18310546875,312.1833190917969L7950.94189453125,310.8083190917969L7949.27490234375,307.92498779296875L7947.2001953125,308.7583312988281C7946.7685546875,308.4250793457031,7946.294921875,308.15045166015625,7945.79150390625,307.9416809082031L7945.5,305.7083435058594L7942.16650390625,305.7083435058594L7941.85009765625,307.9416809082031C7941.341796875,308.1499938964844,7940.875,308.42498779296875,7940.44189453125,308.7583312988281L7938.36669921875,307.92498779296875L7936.7001953125,310.8083190917969L7938.45849609375,312.1833190917969C7938.4248046875,312.45001220703125,7938.3916015625,312.73333740234375,7938.3916015625,313.0C7938.3916015625,313.26666259765625,7938.41650390625,313.54998779296875,7938.45849609375,313.8166809082031L7936.7001953125,315.1916809082031L7938.36669921875,318.07501220703125L7940.44189453125,317.2416687011719C7940.875,317.57501220703125,7941.341796875,317.8500061035156,7941.85009765625,318.0583190917969L7942.16650390625,320.2916564941406L7945.5,320.2916564941406L7945.81689453125,318.0583190917969C7946.3251953125,317.8500061035156,7946.79150390625,317.57501220703125,7947.22509765625,317.2416687011719L7949.2998046875,318.07501220703125L7950.966796875,315.1916809082031L7949.19189453125,313.8166809082031ZM7943.83349609375,315.9166564941406C7942.107421875,315.9166564941406,7940.70849609375,314.5175476074219,7940.70849609375,312.7916564941406C7940.70849609375,311.0657653808594,7942.107421875,309.6666564941406,7943.83349609375,309.6666564941406C7945.55908203125,309.6666564941406,7946.95849609375,311.0657653808594,7946.95849609375,312.7916564941406C7946.95849609375,314.5175476074219,7945.55908203125,315.9166564941406,7943.83349609375,315.9166564941406Z"/></svg>"#;

/// Compact folder states used by the Explorer hierarchy.
pub const EXPLORER_FOLDER_CLOSED_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" d="M2.5 5.25c0-.97.78-1.75 1.75-1.75h4l1.75 2h5.75c.97 0 1.75.78 1.75 1.75v7.5c0 .97-.78 1.75-1.75 1.75H4.25c-.97 0-1.75-.78-1.75-1.75v-9.5Zm1.75.25v9h11.5V7.25H9.18L7.43 5.5H4.25Z"/></svg>"#;
pub const EXPLORER_FOLDER_OPEN_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" d="M2.5 5.25c0-.97.78-1.75 1.75-1.75h4l1.75 2h5.75c.97 0 1.75.78 1.75 1.75v1H6.04l-1.75 6h11.46l1.75-6H10L8.25 5.5h-4v9h.04L2.54 8.5H2.5V5.25Zm2.88 4.75h10.87l-1.17 4H4.21l1.17-4Z"/></svg>"#;

/// The 18 px bulleted-list vector for the `FormattingToolbar` component.
pub const FORMAT_BULLETED_LIST_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 18 18"><path fill="currentColor" transform="translate(-3302 -1482)" d="M3305.0,1486.5L3306.5,1486.5L3306.5,1488.0L3305.0,1488.0L3305.0,1486.5ZM3308.0,1486.5L3317.0,1486.5L3317.0,1488.0L3308.0,1488.0L3308.0,1486.5ZM3305.0,1490.25L3306.5,1490.25L3306.5,1491.75L3305.0,1491.75L3305.0,1490.25ZM3308.0,1490.25L3317.0,1490.25L3317.0,1491.75L3308.0,1491.75L3308.0,1490.25ZM3305.0,1494.0L3306.5,1494.0L3306.5,1495.5L3305.0,1495.5L3305.0,1494.0ZM3308.0,1494.0L3317.0,1494.0L3317.0,1495.5L3308.0,1495.5L3308.0,1494.0Z"/></svg>"#;

/// The 20 px block-quote vector for the `FormattingToolbar` component.
pub const FORMAT_BLOCK_QUOTE_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" transform="translate(-3358 -1481)" d="M3363.833251953125,1495.1666259765625L3367.166748046875,1495.1666259765625L3368.833251953125,1491.8333740234375L3368.833251953125,1486.8333740234375L3363.0,1486.8333740234375L3363.0,1491.8333740234375L3366.333251953125,1491.8333740234375L3363.833251953125,1495.1666259765625ZM3370.5,1495.1666259765625L3373.833251953125,1495.1666259765625L3375.5,1491.8333740234375L3375.5,1486.8333740234375L3369.666748046875,1486.8333740234375L3369.666748046875,1491.8333740234375L3373.0,1491.8333740234375L3370.5,1495.1666259765625Z"/></svg>"#;

/// The 20 px link vector for the `FormattingToolbar` component.
pub const FORMAT_LINK_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" transform="translate(-3398 -1481)" d="M3406.824951171875,1492.175048828125C3407.47509765625,1492.8211669921875,3408.52490234375,1492.8211669921875,3409.175048828125,1492.175048828125L3411.675048828125,1489.675048828125C3412.150634765625,1489.2677001953125,3412.35791015625,1488.628173828125,3412.21142578125,1488.019287109375C3412.06494140625,1487.4105224609375,3411.589599609375,1486.93505859375,3410.980712890625,1486.7886962890625C3410.371826171875,1486.6422119140625,3409.732421875,1486.849365234375,3409.324951171875,1487.324951171875L3408.35009765625,1488.300048828125L3407.166748046875,1487.11669921875L3408.1416015625,1486.1417236328125C3409.444091796875,1484.8392333984375,3411.555908203125,1484.8392333984375,3412.8583984375,1486.1417236328125C3414.160888671875,1487.444091796875,3414.160888671875,1489.555908203125,3412.8583984375,1490.8582763671875L3410.3583984375,1493.3582763671875C3409.733154296875,1493.9842529296875,3408.884765625,1494.3359375,3408.0,1494.3359375C3407.115234375,1494.3359375,3406.266845703125,1493.9842529296875,3405.6416015625,1493.3582763671875L3406.824951171875,1492.175048828125ZM3409.175048828125,1489.824951171875C3408.52490234375,1489.1788330078125,3407.47509765625,1489.1788330078125,3406.824951171875,1489.824951171875L3404.324951171875,1492.324951171875C3403.849365234375,1492.7322998046875,3403.64208984375,1493.371826171875,3403.78857421875,1493.980712890625C3403.93505859375,1494.5894775390625,3404.410400390625,1495.06494140625,3405.019287109375,1495.2113037109375C3405.628173828125,1495.3577880859375,3406.267578125,1495.150634765625,3406.675048828125,1494.675048828125L3407.64990234375,1493.699951171875L3408.833251953125,1494.88330078125L3407.8583984375,1495.8582763671875C3406.555908203125,1497.1607666015625,3404.444091796875,1497.1607666015625,3403.1416015625,1495.8582763671875C3401.839111328125,1494.555908203125,3401.839111328125,1492.444091796875,3403.1416015625,1491.1417236328125L3405.6416015625,1488.6417236328125C3406.266845703125,1488.0157470703125,3407.115234375,1487.6640625,3408.0,1487.6640625C3408.884765625,1487.6640625,3409.733154296875,1488.0157470703125,3410.3583984375,1488.6417236328125L3409.175048828125,1489.824951171875Z"/></svg>"#;

/// The page-break vector used by the editor formatting toolbar. Its folded
/// page outline and dashed horizontal rule match common word-processor
/// page-break controls without depending on text glyph availability.
pub const FORMAT_PAGE_BREAK_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path fill="currentColor" transform="translate(-3420 -1480)" fill-rule="evenodd" d="M3423,1481H3432L3437,1486V1499H3423V1481ZM3424.5,1482.5V1497.5H3435.5V1486.75L3431.25,1482.5H3424.5ZM3433,1483.5V1486H3435.5L3433,1483.5ZM3425.5,1490H3428.5V1491.5H3425.5V1490ZM3430,1490H3432.5V1491.5H3430V1490ZM3434,1490H3435.5V1491.5H3434V1490Z"/></svg>"#;

pub const EDITOR_SPLIT_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><g fill="none" stroke="currentColor" stroke-width="1.5"><rect x="2.5" y="3.5" width="15" height="13" rx="1.5"/><path d="M10 4v12"/></g></svg>"#;
pub const EXPLORER_PANE_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><g fill="none" stroke="currentColor" stroke-width="1.5"><rect x="2.5" y="3.5" width="15" height="13" rx="1.5"/><path d="M7 4v12"/></g></svg>"#;
pub const INSPECTOR_PANE_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><g fill="none" stroke="currentColor" stroke-width="1.5"><rect x="2.5" y="3.5" width="15" height="13" rx="1.5"/><path d="M13 4v12"/></g></svg>"#;

pub const EDITOR_COMMENT_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path d="M5 14H4a1.5 1.5 0 0 1-1.5-1.5v-8A1.5 1.5 0 0 1 4 3h12a1.5 1.5 0 0 1 1.5 1.5v8A1.5 1.5 0 0 1 16 14h-6l-5 3v-3Z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round"/></svg>"#;

pub const WORKSPACE_FOCUS_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path d="M7 3H3v4m10-4h4v4M3 13v4h4m10-4v4h-4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>"#;

pub const WORKSPACE_RESTORE_LAYOUT_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path d="M3 7h4V3m6 0v4h4M7 17v-4H3m14 0h-4v4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/></svg>"#;

pub const WORKSPACE_SEARCH_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><g fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"><circle cx="8.5" cy="8.5" r="5.5"/><path d="m13 13 4 4"/></g></svg>"#;
pub const CHEVRON_DOWN_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path d="m5 7.5 5 5 5-5" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>"#;
pub const CHEVRON_RIGHT_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><path d="m7.5 5 5 5-5 5" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/></svg>"#;

pub const FORMAT_NUMBERED_LIST_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 20 20"><g fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"><path d="M8 5h9M8 10h9M8 15h9M2 3l1.5-1v5M2 7h3M2 11c0-2 3-2 3 0 0 1-3 2-3 4h3"/></g></svg>"#;
