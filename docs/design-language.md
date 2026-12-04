# Visual language

**Purpose:** Document ParchMint's shared visual language for contributors.

The design language uses surface hierarchy, type, spacing, controls, and
interaction states to make the writing workspace quiet and predictable. Content
has the strongest contrast; navigation, settings, and review tools use the same
cues in light and dark appearances.

## Surfaces and separation

Use the semantic surfaces in `components::Surface`: application canvas, sidebar,
panel, manuscript, elevated content, dialog, and status bar. Keep adjoining flat
surfaces unboxed. A one-pixel line in `palette.divider` marks their shared edge:
the navigation rail has a right divider and the status bar has a top divider.
Resizable sidebars keep a wider pointer target around a one-pixel visible line.
Cards, fields, menus, and dialogs can have full outlines because they are distinct
objects. Use shadows only for dialogs and temporary overlays.

## Text and spacing

Use Source Sans 3 for interface text. The shared sizes are 14 px for body text,
12 px for supporting text and labels, 16 px for section headings, and 24 px for
page titles. Manuscript typography follows document styles. Use the shared
4, 8, 12, 16, 24, and 32 px spacing tokens; keep related controls close and give
separate groups more space. Compact controls are 28 px high and regular controls
are 36 px high.

Give non-interactive text a clear role. Use primary text for content, entered
values, and section headings; use secondary text for descriptions, field labels,
breadcrumbs, counts, timestamps, and placeholders. Use `components::page_title`
for page titles and `components::muted_label` for short supporting labels. Keep a
field's persistent label visible when its purpose would otherwise depend on a
placeholder. Empty states should explain the state in one short sentence, with
any available action rendered as a separate button. Do not give static text a
button background, hover state, pointer cursor, or disabled-control color. Pair
status color with a word or icon so meaning does not depend on color alone.
Use sentence case for labels in lists, forms, and navigation.

Keep task surfaces terse. Omit filler such as an unavailable estimate, a subtitle
that repeats the title, or a permanent hint for a familiar control. In the
assistant, reference syntax belongs in a tooltip. Surface a missing value when
it blocks the next action. Put optional explanations behind a disclosure.

## Buttons and text actions

Start with `components::semantic_button` for a standard secondary text button.
Use `components::button_label` and `components::button_style` for other roles,
with the shared control heights and spacing tokens for padding. Choose the
button kind by its purpose:

| Kind | Appearance | Use |
| --- | --- | --- |
| Primary | Accent fill and contrasting text | The main commit or create action in a view or dialog; usually one per action area. |
| Secondary | Panel fill and a thin outline | Alternatives and Cancel beside a primary action. |
| Quiet | No resting fill; subtle hover and focus feedback | Inline actions, list rows, and compact controls. A text-only quiet action needs a clear verb and a reliable hit target. |
| Destructive | Destructive color and an explicit label | The final delete or discard action. |
| Tab | Selected-state fill | Navigation between peer views, never a form submission. |

Write action labels as short verbs or verb phrases in sentence case, such as
“Save”, “Add field”, and “Delete thread”. Keep Cancel before the primary action
in dialog footers. A clickable label is still a button: it needs hover, keyboard
focus, and disabled states. Reserve confirmation for an action that would actually
lose work. Show a configured keyboard shortcut in the tooltip for any action
that has one.

Give quiet navigation controls a visible cue at rest, such as a trailing chevron
on a row that opens another view. Present a selected repository or other
read-only summary as plain content. For mutually exclusive choices, keep each
label stable and move the selection indicator when the choice changes.

Reuse the same picker and item actions wherever a choice appears. Offer valid
choices directly. Keep occasional item operations such as rename and delete in
the same row menu or right-click menu used elsewhere. Make external links
recognizable and visually distinct from static values and commit buttons.

Size a picker to its contents. A short list should show the choices directly.
Add search when the list is long enough to benefit from it. Cap the height of
long lists and keep the primary action visible while the choices scroll.
Check the empty, one-item, and long-list layouts at the smallest supported
window size.

## Icons

Use the pencil SVG catalog through `icons::icon_sized`. Toolbar symbols share a
24 px source grid and render at 20 px with centered optical bounds. Navigation
symbols render at 24 px; small inline actions use 16–18 px. Match visual weight
and vertical alignment before adding an icon to a shared row. Use a familiar
symbol and a short tooltip for frequent compact actions such as copy, refresh,
and close. Use text for a consequential or unfamiliar choice. Check adjacent
icons together: two actions with different meanings should be distinguishable
at their rendered size.

## Account and repository connections

Show the writer's current state when the panel opens. Offer sign-in when it is
needed, a picker when access is available, and the repository name and sync
status for a connected project. Put setup help at the step that needs it.
Distinguish an empty picker from a failed request and give the next action for
each. Keep the chosen destination visible before publishing.

Keep the device code and copy action available while the browser sign-in is
pending. For slow operations, name the operation in progress, acknowledge the
click immediately, and prevent duplicate submissions. Preserve the user's
selection and draft input when a retry is possible.

## Dragging and dropping

Use the shared hierarchy drag gesture for reorderable items: a short movement
threshold separates a click from a drag, a floating copy follows the pointer,
and a thin mint insertion line or outlined destination shows exactly where the
item will land. Keep the source and surrounding layout readable during the drag.
Release anywhere in the window commits the current valid target; Escape or
leaving the window cancels it. Do not require a precise release over a small
handle or start a drag on the initial press. Sections such as metadata visibility
must stay visible even when empty so each destination remains discoverable.

## Color and interaction

Choose colors by role from `ParchMintTheme::palette`, never by a screen-specific
RGB value. Use the accent for the current selection and primary action. Selected
items use the shared subtle accent fill. Focus uses the two-pixel mint focus ring;
errors use the same width with the error color. Disabled controls remain readable
without appearing active.

## Applying the language

Build controls with `components` and take dimensions and type from
`design_tokens`. Put workflow-specific detail in the screen, while shared states
stay in the components. Keep optional detail behind selection, expansion, or a
popover: collapsed Overview cards and groups show chosen fields, expanding a
group also reveals its other fields, and notes show their full text when edited.
A note hover presents its content beside the annotated text; selecting the note
opens a compact editor. Settings
lists identify items without repeating their full configuration. Check the result
in light and dark appearances at normal and compact widths using the
[native UI review](../tests/parchmint-ui-driver/USABILITY.md).
