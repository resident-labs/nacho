/**
 * @typedef {"default" | "accent" | "muted" | "success" | "warning" | "danger"} UiTone
 * @typedef {"xs" | "sm" | "base" | "lg" | "xl"} TextSize
 * @typedef {"primary" | "secondary" | "ghost" | "icon" | "compact_icon" | "circle_send" | "circle_stop" | "danger"} ButtonVariant
 * @typedef {"transparent" | "canvas" | "panel" | "card" | "hover" | "code" | "accent" | "accent_soft" | "success_soft" | "warning_soft" | "danger_soft" | "user_bubble"} SurfaceBg
 * @typedef {"all" | "top" | "bottom" | "left" | "right"} BorderSide
 * @typedef {"start" | "center" | "end" | "stretch"} Align
 * @typedef {"start" | "center" | "end" | "between"} Justify
 * @typedef {"vertical" | "horizontal"} Axis
 * @typedef {"fade_in" | "slide_up" | "slide_down" | "slide_left" | "slide_right" | "scale_in" | "spin" | "pulse"} AnimationKind
 * @typedef {"linear" | "ease_out" | "ease_in_out"} AnimationEasing
 * @typedef {{ kind: AnimationKind, duration_ms: number, easing?: AnimationEasing, repeat?: boolean, live?: boolean }} AnimationSpec
 * @typedef {"normal" | "medium" | "semibold" | "bold"} FontWeightSpec
 * @typedef {{ bg?: string, border?: string, hover_bg?: string, hover_border?: string, text?: string, hover_text?: string }} NodeColors
 * @typedef {{ kind: "url", url: string } | { kind: "asset", name: string } | { kind: "base64", mime_type: string, data_base64: string }} ImageSourceSpec
 * @typedef {"contain" | "cover" | "fill" | "scale_down"} ImageFit
 * @typedef {{ kind: "relative" } | { kind: "absolute", top?: number, right?: number, bottom?: number, left?: number }} PositionSpec
 * @typedef {"auto" | "visible" | "hidden" | "scroll_x" | "scroll_y"} OverflowMode
 * @typedef {"none" | "sm" | "md" | "lg"} ShadowSize
 * @typedef {{ channel: string, payload?: unknown, preview_label?: string }} DragSpec
 * @typedef {{ channel: string, service: string, plugin_id?: string, action_id: string, payload?: unknown }} DropSpec
 * @typedef {"standard" | "virtualized_top" | "virtualized_tail"} ScrollMode
 * @typedef {"bottom" | "top"} MenuPlacement
 * @typedef {"default" | "profile"} DropdownTriggerStyle
 * @typedef {"auto" | "always"} DropdownSearch
 * @typedef {"context" | "add" | "remove"} DiffLineKind
 * @typedef {{ kind?: DiffLineKind, line_no?: number | null, text: string }} DiffLine
 *
 * @typedef {{
 *   axis?: Axis, gap?: number | null, width?: number | null, max_width?: number | null,
 *   height?: number | null, max_height_pct?: number | null, padding_x?: number | null,
 *   padding_y?: number | null, flex_grow?: number | null, bg?: SurfaceBg | null,
 *   border?: BorderSide | null, radius?: number | null, align?: Align | null,
 *   justify?: Justify | null, animation?: AnimationSpec | null, center_x?: boolean,
 *   full_height?: boolean, hover_group?: string | null, reveal_on_hover_group?: string | null,
 *   window_region?: "none" | "drag", colors?: NodeColors, position?: PositionSpec,
 *   overflow?: OverflowMode, z_index?: number, opacity?: number, shadow?: ShadowSize,
 *   drag?: DragSpec, drop?: DropSpec,
 * }} NodeStyle
 *
 * @typedef {{ pinned?: boolean, action_id?: string, payload?: unknown }} DropdownPin
 *
 * @typedef {{
 *   id: string, label: string, value?: string | null, subtitle?: string | null, icon?: string | null,
 *   badge?: string | null, group?: string | null, group_icon?: string | null,
 *   divider?: "none" | "before", active?: boolean, disabled?: boolean, tone?: UiTone,
 *   service?: string, plugin_id?: string, action_id?: string, payload?: unknown,
 *   pin?: DropdownPin | null,
 * }} DropdownItem
 *
 * @typedef {{ title: string, subtitle?: string | null, items?: DropdownItem[] }} DropdownSidePanel
 * @typedef {{ service: string, plugin_id?: string, action_id: string, payload?: unknown }} UiActionTarget
 * @typedef {{ id: string, name: string, mime_type: string, size_bytes: number, data_base64: string }} ImageAttachment
 * @typedef {{ id: string, name: string, mime_type: string, size_bytes: number }} AttachmentRef
 *
 * @typedef {{ type: "box", style?: NodeStyle, children?: UiNode[] }} BoxNode
 * @typedef {{ type: "clickable", id: string, style?: NodeStyle, active?: boolean, service?: string, plugin_id?: string, action_id: string, payload?: unknown, children?: UiNode[], context_menu?: DropdownItem[] }} ClickableNode
 * @typedef {{ type: "scroll", id: string, style?: NodeStyle, mode?: ScrollMode, on_near_start?: UiActionTarget, on_near_end?: UiActionTarget, children?: UiNode[] }} ScrollNode
 * @typedef {{ type: "overlay", id: string, dim_backdrop?: boolean, dismiss?: UiActionTarget, children?: UiNode[] }} OverlayNode
 * @typedef {{ type: "split_pane", id: string, axis?: Axis, initial_ratio_pct?: number, min_first_px?: number, min_second_px?: number, first: UiNode, second: UiNode }} SplitPaneNode
 * @typedef {{ type: "spacer" }} SpacerNode
 * @typedef {{ type: "column", gap?: number, children?: UiNode[] }} ColumnNode
 * @typedef {{ type: "row", gap?: number, children?: UiNode[] }} RowNode
 * @typedef {{ type: "grid", columns: number, gap?: number, children?: UiNode[] }} GridNode
 * @typedef {{ type: "spinner", label?: string | null, size?: number | null }} SpinnerNode
 * @typedef {{ type: "dropdown", id: string, label: string, subtitle?: string | null, icon?: string | null, avatar?: string | null, status_tone?: UiTone | null, variant?: ButtonVariant, trigger_style?: DropdownTriggerStyle, placement?: MenuPlacement, menu_animation?: AnimationSpec | null, search?: DropdownSearch, custom_action?: UiActionTarget | null, items?: DropdownItem[], side_panel?: DropdownSidePanel | null }} DropdownNode
 * @typedef {{ type: "card", title?: string | null, tone?: UiTone, children?: UiNode[] }} CardNode
 * @typedef {{ type: "text", value: string, tone?: UiTone, bold?: boolean }} TextNode
 * @typedef {{ type: "selectable_text", id: string, value: string, size?: TextSize, tone?: UiTone }} SelectableTextNode
 * @typedef {{ type: "rich_text", value: string, size?: TextSize, tone?: UiTone, bold?: boolean, mono?: boolean, color?: string | null, size_px?: number | null, weight?: FontWeightSpec | null }} RichTextNode
 * @typedef {{ type: "markdown", id: string, content: string, stream_smooth?: boolean }} MarkdownNode
 * @typedef {{ type: "icon", name: string, size?: number | null, tone?: UiTone, color?: string | null }} IconNode
 * @typedef {{ type: "image", id: string, source: ImageSourceSpec, width?: number | null, height?: number | null, radius?: number | null, fit?: ImageFit, alt?: string | null, lightbox?: boolean }} ImageNode
 * @typedef {{ type: "avatar", asset: string, size?: number | null, rounded?: number | null }} AvatarNode
 * @typedef {{ type: "status_dot", tone?: UiTone, size?: number | null }} StatusDotNode
 * @typedef {{ type: "code", value: string, language?: string | null }} CodeNode
 * @typedef {{ type: "diff_view", path: string, additions?: number, deletions?: number, lines?: DiffLine[] }} DiffViewNode
 * @typedef {{ type: "badge", label: string, tone?: UiTone }} BadgeNode
 * @typedef {{ type: "button", label: string, action_id: string, tone?: UiTone, payload?: unknown }} ButtonNode
 * @typedef {{ type: "action_button", id: string, label?: string | null, icon?: string | null, tooltip?: string | null, variant?: ButtonVariant, service?: string, plugin_id?: string, action_id: string, payload?: unknown, field_ids?: string[], disabled?: boolean }} ActionButtonNode
 * @typedef {{ type: "list_item", id: string, icon?: string | null, title: string, subtitle?: string | null, trailing?: string | null, badge?: string | null, active?: boolean, service?: string, plugin_id?: string, action_id: string, payload?: unknown }} ListItemNode
 * @typedef {{ type: "toggle_switch", id: string, label?: string | null, checked: boolean, service?: string, plugin_id?: string, action_id: string, payload?: unknown }} ToggleSwitchNode
 * @typedef {{ type: "collapsible", id: string, title: string, subtitle?: string | null, trailing?: string | null, icon?: string | null, tone?: UiTone, default_open?: boolean, live?: boolean, children?: UiNode[] }} CollapsibleNode
 * @typedef {{ type: "text_input", field_id: string, placeholder?: string, value?: string, icon?: string | null, shortcut_hint?: string | null, masked?: boolean, service?: string, plugin_id?: string, submit_action?: string | null }} TextInputNode
 * @typedef {{ label: string, detail?: string | null, insert: string }} Suggestion
 * @typedef {{ trigger: string, items?: Suggestion[] }} SuggestGroup
 * @typedef {{ type: "composer", field_id: string, placeholder?: string, service?: string, plugin_id?: string, action_id: string, supports_attachments?: boolean, attachment_scope?: string | null, attachment_hint?: string | null, bottom_left?: UiNode[], bottom_right?: UiNode[], suggest?: SuggestGroup[] }} ComposerNode
 * @typedef {{ type: "image_gallery", id: string, images?: ImageAttachment[], thumb_size?: number | null }} ImageGalleryNode
 * @typedef {"image" | "markdown" | "code" | "text" | "pdf" | "frame" | "file"} FilePreviewKind
 * @typedef {{ type: "file_preview", id: string, url: string, name: string, mime_type?: string, size_bytes?: number, kind?: FilePreviewKind | string, rendered?: boolean, preview_url?: string | null }} FilePreviewNode
 * @typedef {{ type: "key_value", key: string, value: string }} KeyValueNode
 * @typedef {{ type: "progress", value: number, max: number, label?: string | null }} ProgressNode
 * @typedef {{ type: "window_controls" }} WindowControlsNode
 * @typedef {{ type: "divider" }} DividerNode
 *
 * @typedef {BoxNode | ClickableNode | ScrollNode | OverlayNode | SplitPaneNode | SpacerNode | ColumnNode | RowNode | GridNode | SpinnerNode | DropdownNode | CardNode | TextNode | SelectableTextNode | RichTextNode | MarkdownNode | IconNode | ImageNode | AvatarNode | StatusDotNode | CodeNode | DiffViewNode | BadgeNode | ButtonNode | ActionButtonNode | ListItemNode | ToggleSwitchNode | CollapsibleNode | TextInputNode | ComposerNode | ImageGalleryNode | FilePreviewNode | KeyValueNode | ProgressNode | WindowControlsNode | DividerNode} UiNode
 *
 * @typedef {{
 *   mode?: string | null, canvas?: string | null, surface?: string | null, panel?: string | null,
 *   hover?: string | null, code_bg?: string | null, user_bubble?: string | null, border?: string | null,
 *   text?: string | null, muted?: string | null, accent?: string | null, success?: string | null,
 *   warning?: string | null, danger?: string | null, radius?: number | null,
 * }} ThemePatch
 *
 * @typedef {{ id: string, plugin_id?: string, chord: string, scope?: "global" | "outside_inputs", service: string, action_id: string, payload?: unknown, priority?: number }} UiKeybinding
 *
 * @typedef {{
 *   root?: UiNode | null,
 *   surfaces?: unknown[],
 *   theme?: ThemePatch,
 *   layout?: { use_system_titlebar?: boolean | null },
 *   keybindings?: UiKeybinding[],
 * }} UiSnapshot
 *
 * @typedef {{ surface_id: string, plugin_id: string, service: string, action_id: string, payload: unknown }} UiActionReq
 * @typedef {{ ok: boolean, message?: string | null, data?: unknown }} UiActionRes
 */

export {};
