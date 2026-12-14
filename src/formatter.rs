//! This module is responsible for formatting the GDScript code in memory. It
//! walks the parsed syntax tree and builds the intermediate representation (IR)
//! that the renderer consumes.
//!
//! For each kind of AST node (arrays, dictionaries, functions, lambdas, etc.)
//! it outputs a flat sequence of `RenderElement` IR nodes: plain text, spaces, line
//! breaks, indent groups, and Wadler groups (see renderer for more info about
//! Wadler's pretty printing algorithm).
//!
//! All formatting decisions (where to put spaces, where the code is allowed to
//! have blank lines, whether a container fits on one line or wraps) live here.

use crate::QuoteStyle;
use crate::node_kind::GDScriptNodeKind;
use crate::parser::{ParseInput, RegionWithDisabledFormatting};
use crate::renderer::{GroupParentFit, RangeRenderElement, RangeSourceBytes, RenderElement};
use crate::reorder;
use crate::reorder::DeclarationKind;
use crate::shared_utils::should_annotation_be_inline;

fn begin_indent(render_elements: &mut Vec<RenderElement>, level: u16) -> usize {
    let index = render_elements.len();
    render_elements.push(RenderElement::Indent {
        level,
        child: RangeRenderElement { start: 0, end: 0 },
    });
    index
}

fn finish_indent(render_elements: &mut [RenderElement], indent_index: usize) {
    let first_child = indent_index + 1;
    let end = render_elements.len();
    if let RenderElement::Indent { child, .. } = &mut render_elements[indent_index] {
        *child = RangeRenderElement {
            start: first_child,
            end,
        };
    }
}

fn begin_group(render_elements: &mut Vec<RenderElement>) -> usize {
    let index = render_elements.len();
    render_elements.push(RenderElement::Group {
        children: RangeRenderElement { start: 0, end: 0 },
        parent_fit: GroupParentFit::Full,
    });
    index
}

fn finish_group(render_elements: &mut [RenderElement], group_index: usize) {
    let first_child = group_index + 1;
    let end = render_elements.len();
    if let RenderElement::Group { children, .. } = &mut render_elements[group_index] {
        *children = RangeRenderElement {
            start: first_child,
            end,
        };
    }
}

fn begin_group_until_first_line_break(render_elements: &mut Vec<RenderElement>) -> usize {
    let group_index = begin_group(render_elements);
    if let RenderElement::Group { parent_fit, .. } = &mut render_elements[group_index] {
        *parent_fit = GroupParentFit::UntilFirstLineBreak;
    }
    group_index
}

/// Returns the number of blank lines to output before a declaration of the given
/// kind, based on the user's config. Returns 0 for declarations that don't need
/// extra blank lines (normal spacing applies).
fn get_blank_line_count_before_declaration(input: &ParseInput, kind: GDScriptNodeKind) -> u16 {
    match kind {
        GDScriptNodeKind::Function
        | GDScriptNodeKind::Constructor
        | GDScriptNodeKind::ClassDefinition
        | GDScriptNodeKind::InnerClass => input.blank_lines_around_definitions,
        _ => 0,
    }
}

/// Calculates the blank-line count needed to separate two adjacent
/// declarations.
///
/// Looks at two adjacent declarations and the number of blank lines needed
/// between them, then takes the max of both sides. When the result is zero but
/// `wants_two_blank` is true, it means that neither side directly matches a
/// function/class kind but a comment or annotation leads one that does, we
/// return `blank_lines_around_definitions`.
fn calculate_separator_blank_count(
    input: &ParseInput,
    last_kind: GDScriptNodeKind,
    statement_kind: GDScriptNodeKind,
    wants_two_blank: bool,
) -> u16 {
    let previous_blank_count = get_blank_line_count_before_declaration(input, last_kind);
    let statement_blank_count = get_blank_line_count_before_declaration(input, statement_kind);
    let max_blank_count = previous_blank_count.max(statement_blank_count);
    if max_blank_count == 0 && wants_two_blank {
        input.blank_lines_around_definitions
    } else {
        max_blank_count
    }
}

/// Returns true if the given node kind counts as a "declaration" for the
/// purpose of blank line spacing within a body block (function/class body,
/// etc.): functions, classes, variables, constants, enums, signals, as well
/// as the comments and annotations that lead them.
fn is_declaration(kind: GDScriptNodeKind) -> bool {
    matches!(
        kind,
        GDScriptNodeKind::Function
            | GDScriptNodeKind::Constructor
            | GDScriptNodeKind::ClassDefinition
            | GDScriptNodeKind::Variable
            | GDScriptNodeKind::Const
            | GDScriptNodeKind::Enum
            | GDScriptNodeKind::Signal
            | GDScriptNodeKind::Comment
            | GDScriptNodeKind::Annotation
    )
}

/// Returns true if the given node kind requires two blank lines before it.
fn needs_two_blank_lines(kind: GDScriptNodeKind) -> bool {
    matches!(
        kind,
        GDScriptNodeKind::Function
            | GDScriptNodeKind::ClassDefinition
            | GDScriptNodeKind::InnerClass
            | GDScriptNodeKind::Constructor
    )
}

/// Tracks spacing state that process_source() accumulates as it loops through
/// top-level declarations (vars, funcs, etc. at the root of the script).
struct TopLevelSpacingContext {
    last_output_end: Option<usize>,
    last_declaration_end: Option<usize>,
    last_declaration_kind: Option<GDScriptNodeKind>,
}

struct FormatterContext<'input, 'source, 'output> {
    input: &'input ParseInput<'source>,
    render_elements: &'output mut Vec<RenderElement>,
    disabled_region_index: usize,
    disabled_region_was_emitted: bool,
}

/// Scans the source string for newline (`\n`) characters between `from` and
/// `to` (inclusive) and returns the number of newline characters found.
fn count_newlines(source: &str, from: usize, to: usize) -> usize {
    assert!(to >= from);
    let bytes = source.as_bytes();
    let mut count = 0;
    let mut byte_index = from;
    while byte_index < to {
        if bytes[byte_index] == b'\n' {
            count += 1;
        }
        byte_index += 1;
    }
    count
}

fn has_newline(source: &str, from: usize, to: usize) -> bool {
    assert!(to >= from);
    let bytes = source.as_bytes();
    let mut current_index = from;
    while current_index < to {
        if bytes[current_index] == b'\n' {
            return true;
        }
        current_index += 1;
    }
    false
}

fn is_class_header(kind: GDScriptNodeKind) -> bool {
    matches!(
        kind,
        GDScriptNodeKind::ClassName | GDScriptNodeKind::Extends
    )
}

/// Returns true if the node has an `Annotations` child attached to it.
fn has_own_annotations_child(node: tree_sitter::Node) -> bool {
    let mut child_index = 0;
    while child_index < node.child_count() {
        if let Some(child) = node.child(child_index)
            && GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::Annotations
        {
            return true;
        }
        child_index += 1;
    }
    false
}

/// Returns true if the annotation is an export or onready annotation (this
/// includes @export_range() etc.).
///
/// We want these specific annotations to stay on the same line as the variable
/// declaration they annotate.
fn is_annotation_that_should_stay_inline(source: &str, annotation: tree_sitter::Node) -> bool {
    let mut child_index = 0;
    while child_index < annotation.child_count() {
        if let Some(child) = annotation.child(child_index)
            && GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::Identifier
        {
            let annotation_name = &source[child.start_byte()..child.end_byte()];
            return should_annotation_be_inline(annotation_name);
        }
        child_index += 1;
    }
    false
}

/// Checks the type of an AST node and passes it to the formatter builder
/// function that handles this node kind. This function is called recursively
/// to process all children of the AST node.
fn process_node(context: &mut FormatterContext, node: tree_sitter::Node) {
    let kind = GDScriptNodeKind::get_kind_from_ast_node(node);

    // We reached a leaf AST node after processing all children recursively. We
    // can append the text of this node and return.
    if node.child_count() == 0 {
        let start_byte = node.start_byte();
        let end_byte = node.end_byte();
        if end_byte > start_byte {
            context.render_elements.push(RenderElement::Text {
                range: RangeSourceBytes {
                    start_byte,
                    end_byte,
                },
            });
        }
        return;
    }

    // These nodes should always be output as-is (unless the user has enabled
    // string quote normalization).
    if matches!(
        kind,
        GDScriptNodeKind::String
            | GDScriptNodeKind::StringName
            | GDScriptNodeKind::NodePath
            | GDScriptNodeKind::GetNode
            | GDScriptNodeKind::RegionStart
            | GDScriptNodeKind::RegionEnd
            | GDScriptNodeKind::Error
    ) {
        if context.input.quote_style != QuoteStyle::Preserve
            && matches!(
                kind,
                GDScriptNodeKind::String
                    | GDScriptNodeKind::StringName
                    | GDScriptNodeKind::NodePath
            )
        {
            let string_source = &context.input.source[node.start_byte()..node.end_byte()];
            if let Some(formatted_string) =
                format_string_literal(string_source, context.input.quote_style)
            {
                context
                    .render_elements
                    .push(RenderElement::TextProducedByFormatter(formatted_string));
                return;
            }
        }
        context
            .render_elements
            .push(RenderElement::UnformattedSource {
                range: RangeSourceBytes {
                    start_byte: node.start_byte(),
                    end_byte: node.end_byte(),
                },
            });
        return;
    }

    match kind {
        GDScriptNodeKind::Array
        | GDScriptNodeKind::Dictionary
        | GDScriptNodeKind::EnumeratorList
        | GDScriptNodeKind::Parameters
        | GDScriptNodeKind::Arguments => process_container(context, node),
        GDScriptNodeKind::SubscriptArguments => {
            // Anything like a[b] is parsed as a `subscript` node, but this may
            // be a dictionary access which can wrap across lines or a type hint
            // like `Dictionary[String, String]` which must stay on one line;
            // Official GDScript parser cannot parse line returns in there. So
            // we walk up the AST to check if we are inside a `type` node.
            // The type hint `Dictionary[String, String]` is parsed like this:
            //
            // ```text
            // (type
            // (subscript
            //   (identifier)              ; Dictionary
            //   arguments: (subscript_arguments
            //     (identifier)            ; String
            //     (identifier)))          ; String
            // ```
            //
            // Which is why we walk up the AST to check if we are inside a
            // `type` node.
            //
            // Note: Type hints have a `type` ancestor, while when doing type
            // casts (a as b), they're parsed as the right side of a binary
            // operator with an `as` token.
            let mut is_type_subscript = false;
            let mut ancestor = node.parent();
            while let Some(current) = ancestor {
                let current_kind = GDScriptNodeKind::get_kind_from_ast_node(current);
                if current_kind == GDScriptNodeKind::Type {
                    is_type_subscript = true;
                    break;
                }
                if current_kind == GDScriptNodeKind::BinaryOperator {
                    let mut child_index = 0;
                    while child_index < current.child_count() {
                        if current
                            .child(child_index)
                            .is_some_and(|child| child.kind() == "as")
                        {
                            is_type_subscript = true;
                            break;
                        }
                        child_index += 1;
                    }
                    break;
                }
                if current_kind != GDScriptNodeKind::Subscript
                    && current_kind != GDScriptNodeKind::Other
                {
                    break;
                }
                ancestor = current.parent();
            }
            if is_type_subscript {
                process_children_with_spacing(context, node);
            } else {
                process_container(context, node);
            }
        }
        GDScriptNodeKind::Body | GDScriptNodeKind::ClassBody | GDScriptNodeKind::MatchBody => {
            process_body(context, node, false)
        }
        GDScriptNodeKind::Lambda => process_lambda(context, node),
        GDScriptNodeKind::Function | GDScriptNodeKind::Constructor => {
            process_function(context, node)
        }
        GDScriptNodeKind::Variable
        | GDScriptNodeKind::ExportVariable
        | GDScriptNodeKind::OnReadyVariable
            if has_inline_annotations_child(node) =>
        {
            process_variable(context, node);
        }
        GDScriptNodeKind::SetGet => process_setget(context, node),
        GDScriptNodeKind::ParenthesizedExpression
        | GDScriptNodeKind::Attribute
        | GDScriptNodeKind::Subscript
        | GDScriptNodeKind::Call => {
            // Wrapping the entire expression in a group helps with calculating
            // the length of code segments and knowing where to break lines for
            // vertical spacing in the renderer.
            let group_index = begin_group(context.render_elements);
            process_expression_content(context, node);
            finish_group(context.render_elements, group_index);
        }
        GDScriptNodeKind::BinaryOperator => process_binary_operator(context, node),
        GDScriptNodeKind::Condition => process_conditional_expression(context, node),
        _ => process_children_with_spacing(context, node),
    }
}

fn process_variable(context: &mut FormatterContext<'_, '_, '_>, node: tree_sitter::Node<'_>) {
    let header_group_index = begin_group(context.render_elements);
    // Process the variable header up to, but not including any SetGet child.
    let mut previously_visited_child: Option<tree_sitter::Node> = None;
    let mut current_child_index = 0;
    let mut found_setget_node: Option<tree_sitter::Node> = None;
    while current_child_index < node.child_count() {
        let Some(child) = node.child(current_child_index) else {
            current_child_index += 1;
            continue;
        };
        let child_kind = GDScriptNodeKind::get_kind_from_ast_node(child);
        if child_kind == GDScriptNodeKind::SetGet {
            found_setget_node = Some(child);
            break;
        }
        if let Some(previous_child) = previously_visited_child {
            process_separator_between_sibling_nodes(
                GDScriptNodeKind::Variable,
                context.input.source,
                &previous_child,
                &child,
                context.render_elements,
            );
        }
        process_node(context, child);
        previously_visited_child = Some(child);
        current_child_index += 1;
    }
    finish_group(context.render_elements, header_group_index);
    if let Some(setget) = found_setget_node {
        process_node(context, setget);
    }
}

fn has_inline_annotations_child(node: tree_sitter::Node) -> bool {
    let mut child_index = 0;
    while child_index < node.child_count() {
        if let Some(child) = node.child(child_index)
            && GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::Annotations
        {
            let Some(next_child) = node.child(child_index + 1) else {
                return false;
            };
            return child.end_position().row == next_child.start_position().row;
        }
        child_index += 1;
    }
    false
}

fn is_inline_variable_annotation_arguments(node: tree_sitter::Node) -> bool {
    let Some(annotation) = node.parent() else {
        return false;
    };
    if GDScriptNodeKind::get_kind_from_ast_node(annotation) != GDScriptNodeKind::Annotation {
        return false;
    }
    let Some(annotations) = annotation.parent() else {
        return false;
    };
    if GDScriptNodeKind::get_kind_from_ast_node(annotations) != GDScriptNodeKind::Annotations {
        return false;
    }
    let Some(variable) = annotations.parent() else {
        return false;
    };
    matches!(
        GDScriptNodeKind::get_kind_from_ast_node(variable),
        GDScriptNodeKind::Variable
            | GDScriptNodeKind::ExportVariable
            | GDScriptNodeKind::OnReadyVariable
    ) && has_inline_annotations_child(variable)
}

/// Groups a function header (the declaration line/first line) separately from
/// its body so the complete header, including the return type, is treated as
/// one unit when deciding whether parameters need to be wrapped onto multiple
/// lines.
fn process_function(context: &mut FormatterContext, node: tree_sitter::Node) {
    let group_index = begin_group(context.render_elements);
    let mut previous: Option<tree_sitter::Node> = None;
    let mut child_index = 0;
    while child_index < node.child_count() {
        if let Some(child) = node.child(child_index) {
            match classify_disabled_region_overlap(context, node, child, child_index) {
                DisabledRegionOverlapKind::CoveredFully(disabled_run) => {
                    if child.start_byte() == disabled_run.region.start {
                        if let Some(previous_child) = previous {
                            process_separator_between_sibling_nodes(
                                GDScriptNodeKind::Function,
                                context.input.source,
                                &previous_child,
                                &child,
                                context.render_elements,
                            );
                        }
                        append_current_disabled_region_to_render_elements(context);
                    }
                    let last_covered_child = node
                        .child(disabled_run.last_covered_index)
                        .expect("last_covered_index came from this same node's children");
                    previous = Some(last_covered_child);
                    child_index = disabled_run.last_covered_index + 1;
                    continue;
                }
                DisabledRegionOverlapKind::PartiallyCovered => {
                    process_node(context, child);
                    previous = Some(child);
                    child_index += 1;
                    continue;
                }
                DisabledRegionOverlapKind::None => {}
            }
            let child_kind = GDScriptNodeKind::get_kind_from_ast_node(child);
            if child_kind == GDScriptNodeKind::Body {
                finish_group(context.render_elements, group_index);
                if let Some(previous_child) = previous {
                    process_separator_between_sibling_nodes(
                        GDScriptNodeKind::Function,
                        context.input.source,
                        &previous_child,
                        &child,
                        context.render_elements,
                    );
                }
                process_node(context, child);
                return;
            }

            if let Some(previous_child) = previous {
                process_separator_between_sibling_nodes(
                    GDScriptNodeKind::Function,
                    context.input.source,
                    &previous_child,
                    &child,
                    context.render_elements,
                );
            }
            process_node(context, child);
            previous = Some(child);
        }
        child_index += 1;
    }
    finish_group(context.render_elements, group_index);
}

/// Returns the string with the preferred string delimiters if the user used the
/// option to prefer a specific quote style (' or "). Returns `None` when the
/// original string already uses the preferred quote style to avoid unnecessary
/// processing.
fn format_string_literal(source: &str, quote_style: QuoteStyle) -> Option<String> {
    let preferred_quote = match quote_style {
        QuoteStyle::Single => b'\'',
        QuoteStyle::Double => b'"',
        QuoteStyle::Preserve => return None,
    };
    let prefix_length = if source.starts_with('&') || source.starts_with('^') {
        1
    } else {
        0
    };
    let source_quote = source.as_bytes()[prefix_length];
    if source_quote == preferred_quote {
        return None;
    }

    let delimiter_length = if source[prefix_length..].starts_with("\"\"\"")
        || source[prefix_length..].starts_with("'''")
    {
        3
    } else {
        1
    };
    let preferred_delimiter = match (preferred_quote, delimiter_length) {
        (b'\'', 1) => "'",
        (b'\'', 3) => "'''",
        (b'"', 1) => "\"",
        (b'"', 3) => "\"\"\"",
        _ => unreachable!(),
    };
    let content_start = prefix_length + delimiter_length;
    let content_end = source.len() - delimiter_length;
    let content = &source[content_start..content_end];

    // For now we don't switch delimiters when the contents include the
    // preferred quote signs. This would require parsing and editing the string
    // to rewrite escapes. Can be implemented later if users need it.
    if content.contains(preferred_delimiter) {
        return None;
    }

    let mut output = String::with_capacity(source.len());
    output.push_str(&source[..prefix_length]);
    output.push_str(preferred_delimiter);
    output.push_str(content);
    output.push_str(preferred_delimiter);
    Some(output)
}

/// When the node's child located at start_index onward are annotations, this
/// function scans past all of them to find the next declaration and returns
/// true if it needs two blank lines. We use this so that an annotation leading
/// (i.e. placed right before a declaration) inherits the blank line rules of
/// the declaration it annotates.
fn next_declaration_after_annotations_needs_two_blank_lines(
    node: tree_sitter::Node,
    start_index: u32,
) -> bool {
    let child_count = node.child_count();
    let mut lookahead_index = start_index;
    while lookahead_index < child_count {
        let Some(next_child) = node.child(lookahead_index) else {
            lookahead_index += 1;
            continue;
        };
        let next_kind = GDScriptNodeKind::get_kind_from_ast_node(next_child);
        if next_kind == GDScriptNodeKind::Annotation {
            lookahead_index += 1;
            continue;
        }
        return needs_two_blank_lines(next_kind);
    }
    false
}

/// Returns true when the series of comments starting at start_index is directly above
/// a definition, which means the comment leads (i.e. documents) that definition and should
/// inherit its blank line rules.
///
/// For example in this code:
///
/// # This comment explains x
/// func x(): pass
///
/// Here the comment leads function x(), so we use the function's blank line
/// configuration (e.g. 2 blank lines between functions by default).
fn comment_block_leads_definition(source: &str, node: tree_sitter::Node, start_index: u32) -> bool {
    let child_count = node.child_count();
    let mut comment_scan_index = start_index;
    let mut last_comment_end: Option<usize> = None;
    while comment_scan_index < child_count {
        let Some(comment_scan_child) = node.child(comment_scan_index) else {
            comment_scan_index += 1;
            continue;
        };
        let comment_kind = GDScriptNodeKind::get_kind_from_ast_node(comment_scan_child);
        if comment_kind == GDScriptNodeKind::Comment {
            if let Some(last_comment_end_byte) = last_comment_end {
                if count_newlines(
                    source,
                    last_comment_end_byte,
                    comment_scan_child.start_byte(),
                ) != 1
                {
                    return false;
                }
            }
            last_comment_end = Some(comment_scan_child.end_byte());
            comment_scan_index += 1;
            continue;
        }
        if let Some(last_comment_end_byte) = last_comment_end {
            if is_declaration(comment_kind) {
                return count_newlines(
                    source,
                    last_comment_end_byte,
                    comment_scan_child.start_byte(),
                ) == 1
                    && needs_two_blank_lines(comment_kind);
            }
        }
        break;
    }
    false
}

/// Returns true when the comment block immediately before start_index directly
/// follows a definition. This comment block should remain attached to the
/// definition and not get pushed down by blank line rules.
///
/// NB: this may not be useful very often for end users but it's something we
/// need at GDQuest because we use comments for special processing unsupported
/// by GDScript syntax (a bit like code regions but for custom uses).
fn previous_comment_block_follows_definition(
    source: &str,
    node: tree_sitter::Node,
    start_index: u32,
) -> bool {
    if start_index == 0 {
        return false;
    }

    let mut first_comment_index = start_index - 1;
    let Some(mut first_comment) = node.child(first_comment_index) else {
        return false;
    };
    if GDScriptNodeKind::get_kind_from_ast_node(first_comment) != GDScriptNodeKind::Comment {
        return false;
    }

    while first_comment_index > 0 {
        let Some(previous_comment) = node.child(first_comment_index - 1) else {
            break;
        };
        if GDScriptNodeKind::get_kind_from_ast_node(previous_comment) != GDScriptNodeKind::Comment
            || count_newlines(
                source,
                previous_comment.end_byte(),
                first_comment.start_byte(),
            ) != 1
        {
            break;
        }
        first_comment_index -= 1;
        first_comment = previous_comment;
    }

    if first_comment_index == 0 {
        return false;
    }
    let Some(previous_declaration) = node.child(first_comment_index - 1) else {
        return false;
    };
    needs_two_blank_lines(GDScriptNodeKind::get_kind_from_ast_node(
        previous_declaration,
    )) && count_newlines(
        source,
        previous_declaration.end_byte(),
        first_comment.start_byte(),
    ) == 1
}

/// Formats a code block or definition's body (i.e. function body, class body,
/// match body). Walks children sequentially and inserts spacing between them:
/// we add blank lines around declarations, annotations stay attached to the
/// nearest declaration, and inline comments force their enclosing group to
/// break.
fn process_body(
    context: &mut FormatterContext,
    node: tree_sitter::Node,
    do_add_comma_before_trailing_comment: bool,
) {
    let source = context.input.source;
    let indent_index = begin_indent(context.render_elements, 1);
    let child_count = node.child_count();
    let mut current_index = 0;
    let mut last_processed_child_end_byte: Option<usize> = None;
    let mut last_processed_child_kind: Option<GDScriptNodeKind> = None;
    let mut statement_has_inline_comment = false;

    while current_index < child_count {
        let Some(child) = node.child(current_index) else {
            current_index += 1;
            continue;
        };
        let current_child_kind = GDScriptNodeKind::get_kind_from_ast_node(child);

        // A disabled region's start and end markers can be at different depths
        // in the AST (e.g. the # fmt: off comment can be located at the start
        // of this declaration body, the # fmt: on comment can be located at the
        // end of a sibling node's own if block or for loop body).
        match classify_disabled_region_overlap(context, node, child, current_index) {
            DisabledRegionOverlapKind::CoveredFully(disabled_run) => {
                let region = disabled_run.region;
                if child.start_byte() == region.start {
                    if let Some(previous_end) = last_processed_child_end_byte {
                        // region.start points at the off marker's # character
                        // so we can count the number of newlines between the
                        // previous child and the off marker using the region
                        // start.
                        let newline_count = count_newlines(source, previous_end, region.start);
                        push_separator_for_newline_count(newline_count, context.render_elements);
                    }
                    append_current_disabled_region_to_render_elements(context);
                }
                let last_covered_child = node
                    .child(disabled_run.last_covered_index)
                    .expect("last_covered_index came from this same node's children");
                last_processed_child_end_byte = Some(last_covered_child.end_byte());
                last_processed_child_kind =
                    Some(GDScriptNodeKind::get_kind_from_ast_node(last_covered_child));
                statement_has_inline_comment = false;
                current_index = disabled_run.last_covered_index + 1;
                continue;
            }
            DisabledRegionOverlapKind::PartiallyCovered => {
                // the child's first bytes are already part of a parent region's
                // text; skip adding a separator (it would duplicate whitespace)
                // and process the child directly. process_node() will process
                // children and when it returns we will resume from this child's
                // end byte.
                process_node(context, child);
                last_processed_child_end_byte = Some(child.end_byte());
                last_processed_child_kind = Some(current_child_kind);
                statement_has_inline_comment = false;
                current_index += 1;
                continue;
            }
            DisabledRegionOverlapKind::None => {}
        }

        if current_child_kind == GDScriptNodeKind::SemiColon {
            context.render_elements.push(RenderElement::HardLine);
            last_processed_child_end_byte = Some(child.end_byte());
            last_processed_child_kind = Some(GDScriptNodeKind::SemiColon);
            current_index += 1;
            continue;
        }
        // This is used for cases like a lambda function in a function call, we
        // need to add a delimiter between arguments but the comma should go
        // before any trailing comment on a given line.
        if do_add_comma_before_trailing_comment
            && current_child_kind == GDScriptNodeKind::Comment
            && current_index + 1 == child_count
        {
            context.render_elements.push(RenderElement::TextStatic(","));
        }
        if let Some(previous_end) = last_processed_child_end_byte {
            if last_processed_child_kind == Some(GDScriptNodeKind::SemiColon) {
                let newline_count = count_newlines(source, previous_end, child.start_byte());
                if newline_count >= 2 {
                    context.render_elements.push(RenderElement::BlankLine);
                    context.render_elements.push(RenderElement::BlankLine);
                }
            } else {
                let current_is_declaration = is_declaration(current_child_kind);
                let previous_is_declaration =
                    is_declaration(last_processed_child_kind.unwrap_or(GDScriptNodeKind::Other));
                if last_processed_child_kind == Some(GDScriptNodeKind::Annotation) {
                    if (current_child_kind != GDScriptNodeKind::Annotation
                        && current_child_kind != GDScriptNodeKind::Comment
                        && current_is_declaration
                        && !has_own_annotations_child(child))
                        || has_newline(source, previous_end, child.start_byte())
                    {
                        context.render_elements.push(RenderElement::HardLine);
                    } else {
                        context.render_elements.push(RenderElement::Space);
                    }
                } else if last_processed_child_kind == Some(GDScriptNodeKind::Comment) {
                    if current_child_kind == GDScriptNodeKind::Comment {
                        let comment_block_leads_definition =
                            comment_block_leads_definition(source, node, current_index);
                        if comment_block_leads_definition
                            && previous_comment_block_follows_definition(
                                source,
                                node,
                                current_index,
                            )
                        {
                            push_blank_lines(
                                context.render_elements,
                                context.input.blank_lines_around_definitions,
                            );
                        } else {
                            add_spacing_between_body_children(
                                previous_end,
                                child.start_byte(),
                                context.input,
                                context.render_elements,
                                last_processed_child_kind,
                                current_child_kind,
                                false,
                            );
                        }
                    } else if statement_has_inline_comment {
                        let needs_two_blank_lines = needs_two_blank_lines(current_child_kind);
                        add_spacing_between_body_children(
                            previous_end,
                            child.start_byte(),
                            context.input,
                            context.render_elements,
                            last_processed_child_kind,
                            current_child_kind,
                            needs_two_blank_lines,
                        );
                    } else {
                        context.render_elements.push(RenderElement::HardLine);
                    }
                } else if previous_is_declaration && current_is_declaration {
                    let current_is_annotation = current_child_kind == GDScriptNodeKind::Annotation;
                    let current_target_needs_two_blank_lines = if current_is_annotation {
                        next_declaration_after_annotations_needs_two_blank_lines(
                            node,
                            current_index + 1,
                        )
                    } else if current_child_kind == GDScriptNodeKind::Comment {
                        comment_block_leads_definition(source, node, current_index)
                    } else {
                        needs_two_blank_lines(current_child_kind)
                    };
                    let needs_two_blank_lines = if GDScriptNodeKind::get_kind_from_ast_node(node)
                        == GDScriptNodeKind::ClassBody
                    {
                        let previous_needs_two_blank = needs_two_blank_lines(
                            last_processed_child_kind.unwrap_or(GDScriptNodeKind::Other),
                        );
                        if current_child_kind == GDScriptNodeKind::Comment
                            && !current_target_needs_two_blank_lines
                        {
                            false
                        } else {
                            previous_needs_two_blank || current_target_needs_two_blank_lines
                        }
                    } else {
                        current_target_needs_two_blank_lines
                    };
                    add_spacing_between_body_children(
                        previous_end,
                        child.start_byte(),
                        context.input,
                        context.render_elements,
                        last_processed_child_kind,
                        current_child_kind,
                        needs_two_blank_lines,
                    );
                } else {
                    let newline_count = count_newlines(source, previous_end, child.start_byte());
                    push_separator_for_newline_count(newline_count, context.render_elements);
                }
            }
        }

        process_node(context, child);
        if current_child_kind == GDScriptNodeKind::Comment {
            // Check if this comment sits on the same line as the previous child.
            // To do so, we check if there's a newline between the end of the previous
            // child and the start of this comment.
            if let Some(previous_child_end_byte) = last_processed_child_end_byte {
                statement_has_inline_comment =
                    !has_newline(source, previous_child_end_byte, child.start_byte());
            }
        } else {
            statement_has_inline_comment = false;
        }
        last_processed_child_end_byte = Some(child.end_byte());
        last_processed_child_kind = Some(current_child_kind);
        current_index += 1;
    }
    finish_indent(context.render_elements, indent_index);
}
/// output N blank lines. N=0 outputs nothing, N=1 outputs a single BlankLine, N>=2
/// outputs N BlankLines.
fn push_blank_lines(render_elements: &mut Vec<RenderElement>, count: u16) {
    let mut remaining = count;
    while remaining > 0 {
        render_elements.push(RenderElement::BlankLine);
        remaining -= 1;
    }
}

/// Pushes the separator we need between two sibling nodes based on the number
/// of newlines found between them in the source: 0 newlines keeps them on the
/// same line (a space), 1 newline is a normal line break, and 2+ newlines
/// becomes a a hard line followed by a blank line.
fn push_separator_for_newline_count(
    newline_count: usize,
    render_elements: &mut Vec<RenderElement>,
) {
    if newline_count == 0 {
        render_elements.push(RenderElement::Space);
    } else if newline_count == 1 {
        render_elements.push(RenderElement::HardLine);
    } else {
        render_elements.push(RenderElement::HardLine);
        render_elements.push(RenderElement::BlankLine);
    }
}

/// Represents a sequence of sibling tree-sitter AST nodes covered by one region
/// with disabled formatting. The region's byte range, and the index of the last
/// sibling AST node covered by it. Every sibling in this span gets output as a
/// raw string .
struct DisabledRegionNodeSpan {
    region: RegionWithDisabledFormatting,
    /// The index of the last sibling AST node covered by this region.
    last_covered_index: u32,
}

/// Describes the three ways a child can relate to a disabled region, as seen by whichever
/// loop (process_source(), process_body(), process_children_with_spacing()) is
/// currently iterating its parent's children.
///
/// A disabled formatting region's start and end comments can be at different
/// depths in the tree sitter AST (e.g. the off marker before a function, the on
/// marker inside that function's body). A challenge is that as we go through
/// the tree recursively, the closing marker for the region might be in the
/// middle of a parent AST node. Example:
///
/// # fmt: off
/// func my_func():
///     var my_var  =  "hi"
///     # fmt: on
///     print(  my_var)
///
/// Here the disabling region overlaps the function node and the body node, but
/// does not cover them fully. It should leave the function definition and my_var
/// unformatted but remove the spaces in the print() function call.
enum DisabledRegionOverlapKind {
    /// The node is fully covered by a disabled region. It's safe to skip
    /// checking its children entirely (or, if it is this region's off marker,
    /// to close the region's UnformattedSource).
    CoveredFully(DisabledRegionNodeSpan),
    /// A disabled region starts before the node and ends somewhere inside
    /// the node's own subtree. We need to dive into the node's children
    /// to determine how to handle it.
    PartiallyCovered,
    /// The node is not affected by any disabled region.
    None,
}

fn append_current_disabled_region_to_render_elements(context: &mut FormatterContext) {
    let disabled_region_current = context.input.disabled_regions[context.disabled_region_index];
    context
        .render_elements
        .push(RenderElement::UnformattedSource {
            range: RangeSourceBytes {
                start_byte: disabled_region_current.start,
                end_byte: disabled_region_current.end,
            },
        });
    context.disabled_region_was_emitted = true;
}

/// Classifies how `first_child` relates to the current disabled region.
fn classify_disabled_region_overlap(
    context: &mut FormatterContext,
    node: tree_sitter::Node,
    first_child: tree_sitter::Node,
    first_child_index: u32,
) -> DisabledRegionOverlapKind {
    loop {
        let Some(region) = context
            .input
            .disabled_regions
            .get(context.disabled_region_index)
            .copied()
        else {
            return DisabledRegionOverlapKind::None;
        };
        if first_child.start_byte() < region.end {
            break;
        }
        assert!(
            context.disabled_region_was_emitted,
            "formatter traversal skipped a disabled formatting region"
        );
        context.disabled_region_index += 1;
        context.disabled_region_was_emitted = false;
    }

    let region = context.input.disabled_regions[context.disabled_region_index];
    if first_child.start_byte() < region.start {
        return DisabledRegionOverlapKind::None;
    }

    // A region can end deeper than this level, e.g. an # fmt: off comment that
    // starts before a function and a matching # fmt: on sitting inside that
    // function's body. When first_child only partially overlaps the region this
    // way, there's a partial overlap and we'll have to process its children.
    if first_child.start_byte() != region.start && first_child.end_byte() > region.end {
        return DisabledRegionOverlapKind::PartiallyCovered;
    }

    let child_count = node.child_count();
    let mut last_covered_index = first_child_index;
    let mut scan_index = first_child_index + 1;
    while scan_index < child_count {
        let Some(next_child) = node.child(scan_index) else {
            scan_index += 1;
            continue;
        };
        if next_child.start_byte() >= region.end || next_child.end_byte() > region.end {
            break;
        }
        last_covered_index = scan_index;
        scan_index += 1;
    }
    DisabledRegionOverlapKind::CoveredFully(DisabledRegionNodeSpan {
        region,
        last_covered_index,
    })
}

/// Starts formatting code from the source node (which is the topmost
/// tree-sitter AST node).
fn process_source(context: &mut FormatterContext, node: tree_sitter::Node) {
    // Reordering moves declarations around based on their kind, which would
    // pull code into or out of a # fmt: off disabled region. For now we
    // skip reordering for disabled regions, but in the future we may want
    // to reorder code around disabled regions as well?
    if context.input.reorder_code {
        if context.input.disabled_regions.is_empty() {
            process_source_reorder(context, node);
            return;
        }
        eprintln!(
            "The code uses disabled regions. Reordering is currently incompatible with disabled formatting as it can span any lines and reordering may break the disabled regions. Skipping reordering."
        );
    }
    let source = context.input.source;
    let child_count = node.child_count();
    let mut current_index = 0;
    let mut spacing_context = TopLevelSpacingContext {
        last_output_end: None,
        last_declaration_end: None,
        last_declaration_kind: None,
    };
    // Pending leading block: comments and standalone annotations buffered
    // before the next declaration. Each entry carries the number of source
    // newlines in the gap immediately before it (relative to the previous
    // output or buffered item).
    let mut pending: Vec<(tree_sitter::Node, usize)> = Vec::new();

    while current_index < child_count {
        let Some(child) = node.child(current_index) else {
            current_index += 1;
            continue;
        };

        let kind = GDScriptNodeKind::get_kind_from_ast_node(child);
        // This code is similar to the one in process_body(). See comments
        // there for some explanation of what this does and why it's needed.
        match classify_disabled_region_overlap(context, node, child, current_index) {
            DisabledRegionOverlapKind::CoveredFully(disabled_run) => {
                let region = disabled_run.region;
                if child.start_byte() == region.start {
                    output_pending_before_declaration(
                        context,
                        &mut pending,
                        &spacing_context,
                        child,
                    );
                    append_current_disabled_region_to_render_elements(context);
                }
                let last_covered_child = node
                    .child(disabled_run.last_covered_index)
                    .expect("last_covered_index came from this same node's children");
                spacing_context.last_output_end = Some(last_covered_child.end_byte());
                spacing_context.last_declaration_end = Some(last_covered_child.end_byte());
                spacing_context.last_declaration_kind =
                    Some(GDScriptNodeKind::get_kind_from_ast_node(last_covered_child));
                current_index = disabled_run.last_covered_index + 1;
                continue;
            }
            DisabledRegionOverlapKind::PartiallyCovered => {
                process_node(context, child);
                spacing_context.last_output_end = Some(child.end_byte());
                spacing_context.last_declaration_end = Some(child.end_byte());
                spacing_context.last_declaration_kind = Some(kind);
                current_index += 1;
                continue;
            }
            DisabledRegionOverlapKind::None => {}
        }

        if kind == GDScriptNodeKind::SemiColon {
            // We want to remove semicolons in the formatter. When we encounter
            // one that separates declarations, we put next declarations on a new
            // line.
            context.render_elements.push(RenderElement::HardLine);
            spacing_context.last_output_end = Some(child.end_byte());
            spacing_context.last_declaration_end = Some(child.end_byte());
            spacing_context.last_declaration_kind = Some(GDScriptNodeKind::SemiColon);
            current_index += 1;
            continue;
        }

        if kind == GDScriptNodeKind::Comment || kind == GDScriptNodeKind::Annotation {
            let previous_byte = pending
                .last()
                .map(|pending_item| pending_item.0.end_byte())
                .or(spacing_context.last_output_end);
            let newlines = previous_byte.map_or(0, |previous_end_byte| {
                count_newlines(source, previous_end_byte, child.start_byte())
            });
            pending.push((child, newlines));
            current_index += 1;
            continue;
        }

        output_pending_before_declaration(context, &mut pending, &spacing_context, child);
        process_node(context, child);
        spacing_context.last_output_end = Some(child.end_byte());
        spacing_context.last_declaration_end = Some(child.end_byte());
        spacing_context.last_declaration_kind = Some(kind);
        current_index += 1;
    }

    flush_trailing_pending(context, &pending, spacing_context.last_output_end);
}

/// Outputs pending comments and annotations collected since the previous
/// declaration, deciding where to put them relative to the upcoming declaration.
///
/// The pending list stores pairs of tree-sitter node and newline count since
/// the previous output. Items that are on consecutive lines without blank gaps
/// are emitted first as we walk toward the next declaration. When we run into an
/// item that is separated by a blank line, we stop and leave the remaining
/// items for the next call.
///
/// There are three ways items can be positioned.
///
/// When trailing comments or annotations in the pending list sit one line
/// before a declaration that needs two blank lines, they are split off and
/// emitted right before that declaration as a leading block.
///
/// When every pending item is an annotation and the next declaration is a
/// variable declaration that does not have its own annotations child, the
/// annotations get merged on the same line as the variable declaration,
/// separated by a space.
///
/// In all other cases the pending block is emitted as its own paragraph
/// between the previous and next declarations, with blank line separation as
/// appropriate for the surrounding declarations.
fn output_pending_before_declaration(
    context: &mut FormatterContext,
    pending: &mut Vec<(tree_sitter::Node, usize)>,
    spacing_context: &TopLevelSpacingContext,
    declaration: tree_sitter::Node,
) {
    let source = context.input.source;
    let mut declaration_kind = GDScriptNodeKind::get_kind_from_ast_node(declaration);
    let declaration_start = declaration.start_byte();
    let mut previous_kind = spacing_context
        .last_declaration_kind
        .unwrap_or(GDScriptNodeKind::Other);
    // If we stumble upon a region marker after comments and annotations, we look for a relevant declaration inside the region
    // to determine the spacing around the region. We want to ignore region
    // markers and still apply e.g. 2 blank lines around the region if before
    // and inside the region we have functions for example.
    let is_current_region_start_or_end = declaration_kind == GDScriptNodeKind::RegionEnd
        || previous_kind == GDScriptNodeKind::RegionStart;
    if declaration_kind == GDScriptNodeKind::RegionStart {
        let mut node_following_region_start = declaration.next_named_sibling();
        while let Some(sibling) = node_following_region_start {
            let kind = GDScriptNodeKind::get_kind_from_ast_node(sibling);
            if !matches!(
                kind,
                GDScriptNodeKind::RegionStart
                    | GDScriptNodeKind::Comment
                    | GDScriptNodeKind::Annotation
            ) {
                declaration_kind = kind;
                break;
            }
            node_following_region_start = sibling.next_named_sibling();
        }
    }
    if previous_kind == GDScriptNodeKind::RegionEnd {
        let mut node_preceding_last_region_end = declaration.prev_named_sibling();
        while let Some(sibling) = node_preceding_last_region_end {
            let kind = GDScriptNodeKind::get_kind_from_ast_node(sibling);
            if !matches!(
                kind,
                GDScriptNodeKind::RegionEnd
                    | GDScriptNodeKind::Comment
                    | GDScriptNodeKind::Annotation
            ) {
                previous_kind = kind;
                break;
            }
            node_preceding_last_region_end = sibling.prev_named_sibling();
        }
    }
    let current_needs_two_blank_lines = needs_two_blank_lines(declaration_kind);
    let previous_needs_two_blank_lines = needs_two_blank_lines(previous_kind);
    let wants_two_blank_lines = if is_current_region_start_or_end {
        false
    } else {
        previous_needs_two_blank_lines || current_needs_two_blank_lines
    };
    let separator_blank_count = calculate_separator_blank_count(
        context.input,
        previous_kind,
        declaration_kind,
        wants_two_blank_lines,
    );
    let has_previous_content = spacing_context.last_output_end.is_some();

    if pending.is_empty() {
        if !has_previous_content {
            return;
        }
        let newlines = spacing_context
            .last_declaration_end
            .map_or(0, |previous_end_byte| {
                count_newlines(source, previous_end_byte, declaration_start)
            });
        // A semicolon already output its own HardLine; only add blank lines if the
        // source had blank lines after it.
        if spacing_context.last_declaration_kind == Some(GDScriptNodeKind::SemiColon) {
            if newlines >= 2 {
                push_blank_lines(context.render_elements, separator_blank_count);
            }
            return;
        }
        if is_current_region_start_or_end {
            push_separator_for_newline_count(newlines, context.render_elements);
            return;
        }
        // Uses the number of blank lines requested from the configuration when
        // either the previous or current declaration needs them
        // (function/class/constructor). Otherwise preserve the context.input blank
        // lines up to 1.
        if previous_needs_two_blank_lines || current_needs_two_blank_lines {
            push_blank_lines(context.render_elements, separator_blank_count);
        } else {
            push_separator_for_newline_count(newlines, context.render_elements);
        }
        return;
    }

    let (last_pending_node, last_pending_newlines) =
        pending.last().expect("pending is non-empty at this point");
    let last_pending_end = last_pending_node.end_byte();
    let newline_count_from_last_pending =
        count_newlines(source, last_pending_end, declaration_start);
    let last_on_new_line = *last_pending_newlines >= 1;
    // If there's an @export or an @onready annotation it should go on the same
    // line as the variable declaration. For other annotations we want to keep
    // them on their own lines.
    let mut pending_annotations_can_inline = true;
    let mut pending_index = 0;
    while pending_index < pending.len() {
        let (pending_node, _) = pending[pending_index];
        if GDScriptNodeKind::get_kind_from_ast_node(pending_node) == GDScriptNodeKind::Annotation
            && !is_annotation_that_should_stay_inline(source, pending_node)
        {
            pending_annotations_can_inline = false;
            break;
        }
        pending_index += 1;
    }
    let mut do_write_annotation_inline = pending_annotations_can_inline
        && matches!(
            declaration_kind,
            GDScriptNodeKind::Variable
                | GDScriptNodeKind::ExportVariable
                | GDScriptNodeKind::OnReadyVariable
        )
        && newline_count_from_last_pending == 1
        && pending.last().is_some_and(|(annotation, _)| {
            GDScriptNodeKind::get_kind_from_ast_node(*annotation) == GDScriptNodeKind::Annotation
                && is_annotation_that_should_stay_inline(source, *annotation)
        });
    if do_write_annotation_inline
        && pending.last().is_some_and(|(annotation, _)| {
            let annotation_width = source[annotation.start_byte()..annotation.end_byte()]
                .chars()
                .filter(|character| *character != '\n' && *character != '\r' && *character != '\t')
                .count();
            annotation_width > context.input.max_line_length
        })
    {
        do_write_annotation_inline = false;
    }

    // Walk backward from the end of pending: comments on their own line that
    // have no blank lines between them and the next declaration should come
    // right before that declaration.
    let mut leading_count = 0;
    if has_previous_content
        && current_needs_two_blank_lines
        && !is_current_region_start_or_end
        && newline_count_from_last_pending == 1
        && last_on_new_line
    {
        let len = pending.len();
        let mut reverse_index = len;
        while reverse_index > 0 {
            reverse_index -= 1;
            let (ref item, newline_count) = pending[reverse_index];
            let item_kind = GDScriptNodeKind::get_kind_from_ast_node(*item);
            if (item_kind != GDScriptNodeKind::Comment && item_kind != GDScriptNodeKind::Annotation)
                || newline_count == 0
            {
                break;
            }
            let zero_blank_to_next = if reverse_index + 1 < len {
                pending[reverse_index + 1].1 == 1
            } else {
                newline_count_from_last_pending == 1
            };
            if !zero_blank_to_next {
                break;
            }
            leading_count += 1;
        }
    }

    let leading_block = if leading_count > 0 {
        let split_at = pending.len() - leading_count;
        pending.split_off(split_at)
    } else {
        Vec::new()
    };

    // Recalculate the number of newlines to the declaration after moving a leading
    // block out of `pending`. When a leading block was split off, `pending` may
    // now be empty (count from the previous declaration) or shorter (count from
    // the new last pending item). When no leading block was split, the original
    // count from the last pending item still applies.
    let newline_count_to_declaration = if pending.is_empty() && !leading_block.is_empty() {
        spacing_context
            .last_declaration_end
            .map_or(0, |last_declaration_end_byte| {
                count_newlines(source, last_declaration_end_byte, declaration_start)
            })
    } else if !leading_block.is_empty() {
        let last_pending_end = pending
            .last()
            .expect("pending is non-empty when leading_block is non-empty")
            .0
            .end_byte();
        count_newlines(source, last_pending_end, declaration_start)
    } else {
        newline_count_from_last_pending
    };

    // This loop only emits items separated by 0 or 1 newlines from the
    // previous one (space or hard line). Unlike `flush_trailing_pending`,
    // which emits every remaining item with a blank line for 2+ newlines,
    // this loop stops as soon as it finds a 2+ newline gap: everything from
    // that point on was already split off into `leading_block` above (a
    // leading block always starts right after a blank-line gap), so the
    // `break` here only ever fires when `leading_count` was 0.
    let mut did_output_anything = false;
    let mut read_position = 0;
    while read_position < pending.len() {
        let newline_count_to_item = pending[read_position].1;
        // The very first item right after previous content in the file needs
        // no separator of its own (there is nothing before it to separate
        // from).
        if has_previous_content || read_position != 0 {
            if newline_count_to_item == 0 {
                context.render_elements.push(RenderElement::Space);
            } else if newline_count_to_item == 1 {
                context.render_elements.push(RenderElement::HardLine);
            } else {
                break;
            }
        }
        let (item, _) = pending[read_position];
        process_node(context, item);
        did_output_anything = true;
        read_position += 1;
    }
    pending.drain(0..read_position);

    // When the emit loop stopped at a 2+ newline gap, we have remaining
    // pending items that form their own paragraph. Emit them with an
    // appropriate separator before the block.
    let pending_emitted_as_paragraph = !pending.is_empty();
    if pending_emitted_as_paragraph {
        let attached_to_declaration = newline_count_to_declaration == 1;
        let previous_is_class_header = is_class_header(previous_kind);
        if has_previous_content || did_output_anything {
            if attached_to_declaration {
                if wants_two_blank_lines {
                    context.render_elements.push(RenderElement::BlankLine);
                } else if previous_is_class_header {
                    context.render_elements.push(RenderElement::HardLine);
                } else {
                    let blank_count = pending[0].1.saturating_sub(1).clamp(1, 2);
                    if blank_count >= 2 {
                        context.render_elements.push(RenderElement::BlankLine);
                    } else {
                        context.render_elements.push(RenderElement::HardLine);
                    }
                }
            } else {
                context.render_elements.push(RenderElement::HardLine);
            }
            context.render_elements.push(RenderElement::BlankLine);
        }
        process_pending_block(context, pending);
        // pending is reused across declarations, so we need to clear it here
        // now that its contents have been emitted.
        pending.clear();
    }

    // Both pending and leading_block are empty, and the emit loop consumed
    // everything. Just emit the separator before the declaration.
    if !pending_emitted_as_paragraph && leading_block.is_empty() {
        if do_write_annotation_inline {
            context.render_elements.push(RenderElement::Space);
        } else if !has_previous_content {
            if newline_count_to_declaration == 1 {
                context.render_elements.push(RenderElement::HardLine);
            } else if wants_two_blank_lines {
                push_blank_lines(context.render_elements, separator_blank_count);
            } else {
                context.render_elements.push(RenderElement::HardLine);
                context.render_elements.push(RenderElement::BlankLine);
            }
        } else if wants_two_blank_lines {
            push_blank_lines(context.render_elements, separator_blank_count);
        } else if newline_count_to_declaration == 1 {
            context.render_elements.push(RenderElement::HardLine);
        } else {
            context.render_elements.push(RenderElement::HardLine);
            context.render_elements.push(RenderElement::BlankLine);
        }
        return;
    }

    // pending was fully consumed but there is a leading_block split off.
    if !pending_emitted_as_paragraph && !leading_block.is_empty() {
        if wants_two_blank_lines {
            push_blank_lines(context.render_elements, separator_blank_count);
        } else if newline_count_to_declaration <= 1 {
            context.render_elements.push(RenderElement::HardLine);
        } else {
            context.render_elements.push(RenderElement::HardLine);
            context.render_elements.push(RenderElement::BlankLine);
        }
        process_pending_block(context, &leading_block);
        context.render_elements.push(RenderElement::HardLine);
        return;
    }

    // Here: pending was emitted as a paragraph and we may have a leading
    // block. Emit the trailing separator(s) between the paragraph, the
    // leading block, and the upcoming declaration.
    let attached_to_declaration = newline_count_to_declaration == 1;
    if !leading_block.is_empty() {
        if wants_two_blank_lines {
            push_blank_lines(context.render_elements, separator_blank_count);
        } else {
            context.render_elements.push(RenderElement::HardLine);
        }
        context.render_elements.push(RenderElement::BlankLine);
        process_pending_block(context, &leading_block);
        context.render_elements.push(RenderElement::HardLine);
    } else if attached_to_declaration && do_write_annotation_inline {
        context.render_elements.push(RenderElement::Space);
    } else if attached_to_declaration {
        context.render_elements.push(RenderElement::HardLine);
    } else if current_needs_two_blank_lines {
        let declaration_blank_count =
            get_blank_line_count_before_declaration(context.input, declaration_kind);
        push_blank_lines(context.render_elements, declaration_blank_count);
    } else {
        context.render_elements.push(RenderElement::HardLine);
        context.render_elements.push(RenderElement::BlankLine);
    }
}

/// Outputs a batch of buffered comments or annotations. Iterates through the
/// pending list and inserts spaces, hard lines, or blank lines between items
/// based on the newline counts recorded when they were buffered.
fn process_pending_block(context: &mut FormatterContext, pending: &[(tree_sitter::Node, usize)]) {
    let len = pending.len();
    let mut pending_index = 0;
    while pending_index < len {
        let (child, newlines) = pending[pending_index];
        if pending_index > 0 {
            push_separator_for_newline_count(newlines, context.render_elements);
        }
        process_node(context, child);
        pending_index += 1;
    }
}

/// Outputs any remaining comments or annotations that trailed after the last
/// statement, with spacing based on the source newline count between them. Runs
/// at the end of the file, after all statements are processed.
fn flush_trailing_pending(
    context: &mut FormatterContext,
    pending_ast_nodes: &[(tree_sitter::Node, usize)],
    last_output_end: Option<usize>,
) {
    let mut has_output_any = false;
    let mut current_node_index = 0;
    while current_node_index < pending_ast_nodes.len() {
        let newline_count_to_item = pending_ast_nodes[current_node_index].1;
        // The very first item right after previous content in the file needs
        // no separator of its own (there is nothing before it to separate
        // from).
        if has_output_any || last_output_end.is_some() {
            push_separator_for_newline_count(newline_count_to_item, context.render_elements);
        }
        let (item, _) = pending_ast_nodes[current_node_index];
        process_node(context, item);
        has_output_any = true;
        current_node_index += 1;
    }
}

/// Decides and inserts spacing (blank lines / space / newline) between two
/// sibling nodes in a body block (class body, function body, etc.).
///
/// The function chooses spacing based on:
///
/// - the kind of previous and current child (comment vs non-comment vs declaration)
/// - the number of newlines between AST nodes in the original source code
/// - whether the current node needs structured blank lines (needs_two_blank parameter)
///
/// Special cases:
///
/// - comment followed by a comment: preserve blank lines, max at 1.
/// - comment followed by a non-comment node: attach the comment to the next
///   line if the source code had no blank line, otherwise use the target count if
///   needs_two_blank is true.
/// - non-comment followed by non-comment: use target count if needs_two_blank,
///   otherwise use 1 newline.
/// - other cases: preserve up to 1 blank line (e.g. if source had 2+ blank
///   lines), else insert one newline.
fn add_spacing_between_body_children(
    previous_end: usize,
    current_start: usize,
    input: &ParseInput,
    render_elements: &mut Vec<RenderElement>,
    previous_kind: Option<GDScriptNodeKind>,
    current_kind: GDScriptNodeKind,
    needs_two_blank: bool,
) {
    let source = input.source;
    let newline_count = count_newlines(source, previous_end, current_start);
    let current_blank_count = get_blank_line_count_before_declaration(input, current_kind);
    let target_blank_line_count = if current_blank_count == 0 {
        input.blank_lines_around_definitions
    } else {
        current_blank_count
    };
    if newline_count == 0 {
        render_elements.push(RenderElement::Space);
    } else if previous_kind == Some(GDScriptNodeKind::Comment)
        && current_kind == GDScriptNodeKind::Comment
    {
        // Series of comments: preserve up to 1 blank line.
        render_elements.push(RenderElement::HardLine);
        if newline_count != 1 {
            render_elements.push(RenderElement::BlankLine);
        }
    } else if previous_kind == Some(GDScriptNodeKind::Comment) {
        // Comment followed by non-comment node: attach comment to next line if
        // there are 0 blank lines between them in source, else use target
        // count.
        if newline_count == 1 {
            render_elements.push(RenderElement::HardLine);
        } else if needs_two_blank {
            push_blank_lines(render_elements, target_blank_line_count);
        } else {
            // this is a comment before something other than a declaration, fall
            // back to limiting to 1 empty line.
            render_elements.push(RenderElement::HardLine);
            render_elements.push(RenderElement::BlankLine);
        }
    } else if needs_two_blank {
        push_blank_lines(render_elements, target_blank_line_count);
    } else if newline_count >= 2 {
        // the node is neither a comment nor a declaration, with 2+ newlines in
        // source. We limit to 1 blank line.
        render_elements.push(RenderElement::HardLine);
        render_elements.push(RenderElement::BlankLine);
    } else {
        render_elements.push(RenderElement::HardLine);
    }
}

/// Formats a setget node (setter/getter definitions). Outputs the first child
/// (the value), then indents and formats the setter/getter bodies on separate
/// lines.
fn process_setget(context: &mut FormatterContext, node: tree_sitter::Node) {
    let child_count = node.child_count();
    if child_count == 0 {
        return;
    }
    if let Some(first) = node.child(0) {
        process_node(context, first);
    }
    if child_count > 1 {
        context.render_elements.push(RenderElement::HardLine);
        let indent_index = begin_indent(context.render_elements, 1);
        let mut inner = 1;
        let mut previous: Option<tree_sitter::Node> = None;
        while inner < child_count {
            if let Some(inner_child) = node.child(inner) {
                if let Some(ref previous_child) = previous {
                    process_separator_between_sibling_nodes(
                        GDScriptNodeKind::SetGet,
                        context.input.source,
                        previous_child,
                        &inner_child,
                        context.render_elements,
                    );
                }
                process_node(context, inner_child);
                previous = Some(inner_child);
            }
            inner += 1;
        }
        finish_indent(context.render_elements, indent_index);
    }
}

/// Formats comma-separated containers (arrays, dictionaries, enum lists,
/// function parameters, function call arguments). Wraps content in a Group so
/// the renderer can choose between single-line or multi-line output. Optionally
/// adds trailing commas, handles placing inline comments after commas, and
/// handles empty or single-element containers too which render inline
fn process_container(context: &mut FormatterContext, node: tree_sitter::Node) {
    let node_kind = GDScriptNodeKind::get_kind_from_ast_node(node);
    let child_count = node.child_count();
    // The style guide requires enum members to be written vertically, even
    // when the list would fit on one line. Empty enums are the only exception.
    if child_count < 3 && node_kind != GDScriptNodeKind::EnumeratorList {
        if let Some(open) = node.child(0) {
            process_node(context, open);
        }
        if node_kind == GDScriptNodeKind::Dictionary {
            context.render_elements.push(RenderElement::Space);
        }
        if let Some(close) = node.child(1) {
            process_node(context, close);
        }
        return;
    }

    let is_function_parameters = node_kind == GDScriptNodeKind::Parameters
        && node.parent().is_some_and(|parent| {
            matches!(
                GDScriptNodeKind::get_kind_from_ast_node(parent),
                GDScriptNodeKind::Function | GDScriptNodeKind::Constructor
            )
        });
    let group_index = if is_function_parameters
        || (node_kind == GDScriptNodeKind::Arguments
            && is_inline_variable_annotation_arguments(node))
    {
        None
    } else {
        Some(begin_group(context.render_elements))
    };

    /// Returns `true` if the annotation arguments should break to new lines
    /// (because they are beyond the max line length).
    fn should_annotation_arguments_break(
        context: &FormatterContext,
        node: tree_sitter::Node,
    ) -> bool {
        let Some(annotation) = node.parent() else {
            return false;
        };
        if GDScriptNodeKind::get_kind_from_ast_node(annotation) != GDScriptNodeKind::Annotation {
            return false;
        }
        // We counting the line length to determine breaking in the IR. Normally
        // I let the renderer handle the break decisions But right now the
        // renderer gets the IR and not the source AST and it's easier to count
        // line length here.
        let annotation_source =
            &context.input.source[annotation.start_byte()..annotation.end_byte()];
        annotation_source
            .chars()
            .filter(|character| *character != '\n' && *character != '\r' && *character != '\t')
            .count()
            > context.input.max_line_length
    }
    let should_break_annotation_arguments = should_annotation_arguments_break(context, node);

    if let Some(open) = node.child(0) {
        process_node(context, open);
    }
    let needs_inner_space =
        node_kind == GDScriptNodeKind::EnumeratorList || node_kind == GDScriptNodeKind::Dictionary;
    if needs_inner_space {
        context
            .render_elements
            .push(RenderElement::SpaceSingleLineOnly);
    }
    context.render_elements.push(RenderElement::SoftLine);

    // When we have delimiters like in a function calls, we apply just one
    // indent. We don't treat them as continuation lines.
    let indent_index = begin_indent(context.render_elements, 1);

    let mut has_comment = false;
    let mut last_was_comment = false;
    let mut trailing_comma_handled = false;
    let mut index = 1;
    let mut previous: Option<tree_sitter::Node> = None;
    let mut skip_next_separator = false;
    while index < child_count - 1 {
        if let Some(child) = node.child(index) {
            match classify_disabled_region_overlap(context, node, child, index) {
                DisabledRegionOverlapKind::CoveredFully(disabled_run) => {
                    if child.start_byte() == disabled_run.region.start {
                        if !skip_next_separator {
                            if let Some(previous_child) = previous {
                                process_separator_between_sibling_nodes(
                                    node_kind,
                                    context.input.source,
                                    &previous_child,
                                    &child,
                                    context.render_elements,
                                );
                            }
                        }
                        append_current_disabled_region_to_render_elements(context);
                    }
                    let last_covered_child = node
                        .child(disabled_run.last_covered_index)
                        .expect("last_covered_index came from this same node's children");
                    let last_covered_kind =
                        GDScriptNodeKind::get_kind_from_ast_node(last_covered_child);
                    has_comment = true;
                    last_was_comment = last_covered_kind == GDScriptNodeKind::Comment;
                    trailing_comma_handled = last_covered_kind == GDScriptNodeKind::TokenComma;
                    skip_next_separator = false;
                    previous = Some(last_covered_child);
                    index = disabled_run.last_covered_index + 1;
                    continue;
                }
                DisabledRegionOverlapKind::PartiallyCovered => {
                    process_node(context, child);
                    has_comment = true;
                    last_was_comment = false;
                    skip_next_separator = false;
                    previous = Some(child);
                    index += 1;
                    continue;
                }
                DisabledRegionOverlapKind::None => {}
            }
            let child_kind = GDScriptNodeKind::get_kind_from_ast_node(child);
            if index == child_count - 2 && child_kind == GDScriptNodeKind::TokenComma {
                index += 1;
                continue;
            }
            let is_comment = child_kind == GDScriptNodeKind::Comment;
            if is_comment && index == child_count - 2 {
                let previous_kind = previous.map_or(GDScriptNodeKind::Other, |previous_child| {
                    GDScriptNodeKind::get_kind_from_ast_node(previous_child)
                });
                // Skip inserting a trailing comma before a trailing comment when
                // the previous element is a comma (already trailing) or another
                // comment (comment block, not an element needing a comma).
                if previous_kind != GDScriptNodeKind::TokenComma
                    && previous_kind != GDScriptNodeKind::Comment
                {
                    let text_index = context.render_elements.len() + 1;
                    context.render_elements.push(RenderElement::Branch {
                        if_single_line: None,
                        if_multiline: Some(RangeRenderElement {
                            start: text_index,
                            end: text_index + 1,
                        }),
                    });
                    context.render_elements.push(RenderElement::TextStatic(","));
                    context.render_elements.push(RenderElement::Space);
                    skip_next_separator = true;
                    trailing_comma_handled = true;
                }
            }
            if is_comment {
                has_comment = true;
            }
            if !skip_next_separator {
                if let Some(ref previous_child) = previous {
                    let previous_kind = GDScriptNodeKind::get_kind_from_ast_node(*previous_child);
                    if previous_kind == GDScriptNodeKind::Comment {
                        context.render_elements.push(RenderElement::HardLine);
                    } else {
                        process_separator_between_sibling_nodes(
                            node_kind,
                            context.input.source,
                            previous_child,
                            &child,
                            context.render_elements,
                        );
                    }
                }
            }
            // Preserve up to one blank line used to group elements in
            // "containers" like enums.
            if let Some(previous_child) = previous
                && child_kind != GDScriptNodeKind::Comment
                && count_newlines(
                    context.input.source,
                    previous_child.end_byte(),
                    child.start_byte(),
                ) > 1
            {
                context.render_elements.push(RenderElement::BlankLine);
            }
            skip_next_separator = false;
            process_node(context, child);
            if child_kind == GDScriptNodeKind::TokenComma {
                let mut next_is_comment = false;
                let mut next_same_line = false;
                if index + 1 < child_count {
                    if let Some(next) = node.child(index + 1) {
                        next_is_comment = GDScriptNodeKind::get_kind_from_ast_node(next)
                            == GDScriptNodeKind::Comment;
                        if next_is_comment {
                            next_same_line = !has_newline(
                                context.input.source,
                                child.end_byte(),
                                next.start_byte(),
                            );
                        }
                    }
                }
                if next_is_comment {
                    if next_same_line {
                        context.render_elements.push(RenderElement::Space);
                    } else {
                        context.render_elements.push(RenderElement::HardLine);
                    }
                } else {
                    context.render_elements.push(RenderElement::SoftLine);
                    context
                        .render_elements
                        .push(RenderElement::SpaceSingleLineOnly);
                }
                skip_next_separator = true;
            }
            previous = Some(child);
            last_was_comment = is_comment;
        }
        index += 1;
    }

    /// Returns true if the node or any of its children contains a lambda. Lambda
    /// bodies force every enclosing delimiter to use a multiline layout.
    fn contains_lambda_node(node: tree_sitter::Node) -> bool {
        if GDScriptNodeKind::get_kind_from_ast_node(node) == GDScriptNodeKind::Lambda {
            return true;
        }
        let mut child_index = 0;
        while child_index < node.child_count() {
            if let Some(child) = node.child(child_index)
                && contains_lambda_node(child)
            {
                return true;
            }
            child_index += 1;
        }
        false
    }

    // A container's children are: [open_delimiter, elements_and_commas...,
    // close_delimiter]. The minimal single-element form is 3 children
    // ([open, element, close]); child_count >= 4 means there is either a
    // trailing comma on a single element or more than one element. In both
    // cases we ensure there is a trailing comma in broken layout and check
    // the source for a forced line break.
    const MIN_CHILD_COUNT_BEYOND_SINGLE_ELEMENT: u32 = 4;
    let contains_more_than_one_element = child_count >= MIN_CHILD_COUNT_BEYOND_SINGLE_ELEMENT;
    let is_non_empty_enum = node_kind == GDScriptNodeKind::EnumeratorList;
    let mut contains_lambda = false;
    let mut child_index = 1;
    while child_index < child_count - 1 {
        if let Some(child) = node.child(child_index)
            && contains_lambda_node(child)
        {
            contains_lambda = true;
            break;
        }
        child_index += 1;
    }
    // A single lambda in an array, dict, or function call will cause a syntax
    // error with a broken layout unless we wrap it in parentheses or insert a
    // trailing comma on the last line. We use a trailing comma for now.
    let is_single_lambda = child_count == 3
        && node.child(1).is_some_and(|child| {
            GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::Lambda
        });
    // This works around an edge case of the GDScript parser in Godot failing to
    // parse an unparenthesized lambda argument if its final statement is match
    // and the formatter adds a comma to the last match branch.
    let is_unparenthesized_lambda_with_match = is_single_lambda
        && node_kind == GDScriptNodeKind::Arguments
        && node.child(1).is_some_and(lambda_ends_with_match_node);
    let needs_lambda_trailing_comma = is_single_lambda
        && matches!(
            node_kind,
            GDScriptNodeKind::Array | GDScriptNodeKind::Arguments
        )
        && !is_unparenthesized_lambda_with_match;
    let lambda_has_trailing_comment = is_single_lambda
        && node
            .child(1)
            .is_some_and(is_lambda_body_ending_with_comment);
    if (contains_more_than_one_element || needs_lambda_trailing_comma)
        && !trailing_comma_handled
        && !last_was_comment
        && !lambda_has_trailing_comment
    {
        let text_index = context.render_elements.len() + 1;
        context.render_elements.push(RenderElement::Branch {
            if_single_line: None,
            if_multiline: Some(RangeRenderElement {
                start: text_index,
                end: text_index + 1,
            }),
        });
        context.render_elements.push(RenderElement::TextStatic(","));
    }

    // A single enum member also needs a trailing comma as it's always multiline
    // (even if it fits on one line).
    if is_non_empty_enum && !contains_more_than_one_element && !trailing_comma_handled {
        context.render_elements.push(RenderElement::TextStatic(","));
    }

    if is_non_empty_enum || contains_lambda {
        context
            .render_elements
            .push(RenderElement::ForceBreakingParent);
    }

    finish_indent(context.render_elements, indent_index);

    if should_break_annotation_arguments {
        context
            .render_elements
            .push(RenderElement::ForceBreakingParent);
    }

    if has_comment {
        context.render_elements.push(RenderElement::HardLine);
    } else {
        context.render_elements.push(RenderElement::SoftLine);
    }
    if needs_inner_space {
        context
            .render_elements
            .push(RenderElement::SpaceSingleLineOnly);
    }

    if let Some(close) = node.child(child_count - 1) {
        process_node(context, close);
    }

    if let Some(group_index) = group_index {
        finish_group(context.render_elements, group_index);
    }
}

/// Processes part of an expression and appends render elements, without
/// creating a new group. This recursively processes child nodes as an
/// expression can contain sub-expressions, operators, lambda functions, etc.
///
/// The IR for everything visited is added to `render_elements`.
fn process_expression_content(context: &mut FormatterContext, node: tree_sitter::Node) {
    match GDScriptNodeKind::get_kind_from_ast_node(node) {
        GDScriptNodeKind::Attribute => {
            process_attribute(context, node);
            return;
        }
        GDScriptNodeKind::Subscript | GDScriptNodeKind::Call => {
            process_children_with_spacing(context, node);
            return;
        }
        GDScriptNodeKind::ParenthesizedExpression => {}
        // As we dive down the AST, we can stumble upon anything. For example,
        // an attribute call can be a method call that within the arguments has
        // a lambda function wrapped in parentheses or anything else. When we
        // stumble upon something like that, we need to process those nodes
        // recursively.
        _ => {
            process_node(context, node);
            return;
        }
    }

    let child_count = node.child_count();
    if child_count < 3 {
        process_children_with_spacing(context, node);
        return;
    }

    let inner_self_indents = if let Some(first_inner) = node.child(1) {
        matches!(
            GDScriptNodeKind::get_kind_from_ast_node(first_inner),
            GDScriptNodeKind::Lambda | GDScriptNodeKind::Array | GDScriptNodeKind::Dictionary
        )
    } else {
        false
    };
    if inner_self_indents {
        let is_lambda_argument = node.child(1).is_some_and(|first_inner| {
            GDScriptNodeKind::get_kind_from_ast_node(first_inner) == GDScriptNodeKind::Lambda
                && node.parent().is_some_and(|parent| {
                    GDScriptNodeKind::get_kind_from_ast_node(parent) == GDScriptNodeKind::Arguments
                })
        });
        let is_parenthesized_lambda = child_count == 3;
        if is_lambda_argument && is_parenthesized_lambda {
            // Lambda functions have a quirk when they're part of an argument
            // list and surrounded by parentheses. The closing parenthesis
            // should be indented like the lambda body, otherwise users will get
            // a parse error.
            if let Some(open) = node.child(0) {
                process_node(context, open);
            }
            if let Some(lambda) = node.child(1) {
                process_node(context, lambda);
            }
            if let Some(close) = node.child(2) {
                let indent_index = begin_indent(context.render_elements, 1);
                process_node(context, close);
                finish_indent(context.render_elements, indent_index);
            }
            return;
        }
        process_children_with_spacing(context, node);
        return;
    }

    if let Some(open) = node.child(0) {
        process_node(context, open);
    }

    context.render_elements.push(RenderElement::SoftLine);
    let indent_index = begin_indent(context.render_elements, 1);

    let end = child_count - 1;
    let mut index: u32 = 1;
    let mut previous: Option<tree_sitter::Node> = None;
    while index < end {
        if let Some(child) = node.child(index) {
            if let Some(ref previous_child) = previous {
                process_separator_between_sibling_nodes(
                    GDScriptNodeKind::ParenthesizedExpression,
                    context.input.source,
                    previous_child,
                    &child,
                    context.render_elements,
                );
            }
            process_node(context, child);
            previous = Some(child);
        }
        index += 1;
    }

    finish_indent(context.render_elements, indent_index);
    context.render_elements.push(RenderElement::SoftLine);

    if let Some(close) = node.child(child_count - 1) {
        process_node(context, close);
    }
}

/// Finds and returns the unnamed operator token between a binary expression's
/// operands.
///
/// Tree-sitter gives every `binary_operator` node a named `left` field and a
/// named `right` field. Each field contains the parsed expression on that side
/// of the operator and the operator is an unnamed token child of the enclosing
/// binary expression. For example:
///
/// ```gdscript
/// (
///     a
///     # Explain the next condition.
///     || b
/// ):
/// ```
///
/// The AST for this may look like:
///
/// ```text
/// (parenthesized_expression
///   (binary_operator
///     left: (identifier)      ; a
///     (comment)               ; # Explain the next condition.
///     right: (identifier)))   ; b
/// ```
///
/// Here, left is just `a` and right is `b`. The comment is before the `||` operator,
/// but we could also have cases where it is after the `||` operator. That is why we
/// need to look for the operator itself.
fn binary_operator_token(node: tree_sitter::Node) -> Option<tree_sitter::Node> {
    let left = node.child_by_field_name("left")?;
    let right = node.child_by_field_name("right")?;
    let mut child_index = 0;
    while child_index < node.child_count() {
        if let Some(child) = node.child(child_index) {
            if child.start_byte() >= left.end_byte()
                && child.end_byte() <= right.start_byte()
                && GDScriptNodeKind::get_kind_from_ast_node(child) != GDScriptNodeKind::Comment
            {
                return Some(child);
            }
        }
        child_index += 1;
    }
    None
}

/// Formats BinaryOperator nodes. Homogeneous operator chains use balanced
/// groups to distribute operands and wrap before operators. Standalone boolean
/// expressions gain parentheses when they wrap, as GDScript otherwise has no
/// implicit line continuation.
fn process_binary_operator(context: &mut FormatterContext, node: tree_sitter::Node) {
    struct BinaryChainSegment<'a> {
        operator: Option<tree_sitter::Node<'a>>,
        binary_node: Option<tree_sitter::Node<'a>>,
        expression: tree_sitter::Node<'a>,
    }

    let child_count = node.child_count();
    if child_count < 3 {
        process_children_with_spacing(context, node);
        return;
    }

    let operator_text = if let Some(operator) = binary_operator_token(node) {
        &context.input.source[operator.start_byte()..operator.end_byte()]
    } else {
        ""
    };
    let is_and_or = operator_text == "and" || operator_text == "or";

    let mut has_line_continuation = false;
    let mut current_index = 0;
    while current_index < child_count {
        if let Some(c) = node.child(current_index) {
            if GDScriptNodeKind::get_kind_from_ast_node(c) == GDScriptNodeKind::LineContinuation {
                has_line_continuation = true;
                break;
            }
        }
        current_index += 1;
    }
    let is_in_single_indent_container = expression_is_in_single_indent_container(node);
    if has_line_continuation || (!is_and_or && !is_in_single_indent_container) {
        let left_call_group = context.render_elements.len();
        process_children_with_spacing(context, node);

        // The operator cannot wrap on its own here. Let the left call's
        // arguments account for the suffix rendered after the closing paren.
        if !has_line_continuation
            && node.child(0).is_some_and(|child| {
                GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::Call
            })
            && let Some(RenderElement::Group { children, .. }) =
                context.render_elements.get(left_call_group)
        {
            let call_start = children.start;
            let call_end = children.end;
            let suffix_end = context.render_elements.len();
            for element in &context.render_elements[call_end..suffix_end] {
                let text = match element {
                    RenderElement::Text { range } | RenderElement::UnformattedSource { range } => {
                        &context.input.source[range.start_byte..range.end_byte]
                    }
                    RenderElement::TextStatic(text) => text,
                    RenderElement::TextProducedByFormatter(text) => text.as_str(),
                    RenderElement::Space | RenderElement::Group { .. } => continue,
                    _ => return,
                };
                if text.contains('\n') {
                    return;
                }
            }
            for index in call_start..call_end {
                if let RenderElement::Group { children, .. } = &mut context.render_elements[index]
                    && children.end == call_end
                {
                    children.end = suffix_end;
                    finish_group(context.render_elements, left_call_group);
                    break;
                }
            }
        }
        return;
    }

    // Flattens a chain of the same binary operator expressions (like a and b
    // and c or a + b + c) into a list of segments so the renderer can balance
    // all of its line-break choices in one group. This is a layout
    // transformation; the AST structure still determines the expression's
    // precedence and evaluation order.
    //
    // The tree sitter parser represents a left-associative chain like
    // `a and b and c` as nested binary operator nodes. Concretely, it gives
    // you an AST like this:
    //
    // ```text
    // (binary_operator
    //     left: (binary_operator
    //         left: (identifier)
    //         right: (identifier))
    //     right: (identifier))
    // ```
    //
    // To format the whole chain as a balanced group, we walk down the
    // left-hand side while the operator text matches (for example, all `+`),
    // and we collect nodes into the `levels` list. We don't flatten mixed
    // operators like as `a and b or c` together because their nested structure
    // reflects the language's precedence and associativity rules for operators
    // and lets each expression be formatted by its own group. Then we build
    // segments from the deepest child going up: the leftmost operand has no
    // operator, and each following segment pairs an operator with its
    // right-hand side operand AST node.
    //
    // NOTE (Nathan): It's limited right now, maybe later we can handle mixed
    // operators somehow.
    let mut segments = Vec::with_capacity(child_count as usize);
    let mut levels: Vec<tree_sitter::Node> = Vec::with_capacity(child_count as usize);
    let mut current_node = node;
    while let Some(left) = current_node.child_by_field_name("left") {
        if GDScriptNodeKind::get_kind_from_ast_node(left) == GDScriptNodeKind::BinaryOperator {
            let left_operator_text = if let Some(operator) = binary_operator_token(left) {
                &context.input.source[operator.start_byte()..operator.end_byte()]
            } else {
                ""
            };
            if left_operator_text == operator_text {
                levels.push(current_node);
                current_node = left;
                continue;
            }
        }
        break;
    }
    if let Some(left) = current_node.child_by_field_name("left") {
        segments.push(BinaryChainSegment {
            operator: None,
            binary_node: None,
            expression: left,
        });
    }
    let mut has_comment = false;
    let mut child_index = 0;
    while child_index < current_node.child_count() {
        if let Some(child) = current_node.child(child_index) {
            if GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::Comment {
                segments.push(BinaryChainSegment {
                    operator: None,
                    binary_node: None,
                    expression: child,
                });
                has_comment = true;
            }
        }
        child_index += 1;
    }
    if let Some(right) = current_node.child_by_field_name("right") {
        segments.push(BinaryChainSegment {
            operator: binary_operator_token(current_node),
            binary_node: Some(current_node),
            expression: right,
        });
    }
    let mut level_index = levels.len();
    while level_index > 0 {
        level_index -= 1;
        let level = levels[level_index];
        let mut child_index = 0;
        while child_index < level.child_count() {
            if let Some(child) = level.child(child_index) {
                if GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::Comment {
                    segments.push(BinaryChainSegment {
                        operator: None,
                        binary_node: None,
                        expression: child,
                    });
                    has_comment = true;
                }
            }
            child_index += 1;
        }
        if let Some(right) = level.child_by_field_name("right") {
            segments.push(BinaryChainSegment {
                operator: binary_operator_token(level),
                binary_node: Some(level),
                expression: right,
            });
        }
    }

    let needs_parentheses_when_broken = is_and_or && !is_in_single_indent_container;
    let outer_group_index = if needs_parentheses_when_broken {
        let group_index = begin_group(context.render_elements);
        let branch_start = context.render_elements.len() + 1;
        context.render_elements.push(RenderElement::Branch {
            if_single_line: None,
            if_multiline: Some(RangeRenderElement {
                start: branch_start,
                end: branch_start + 2,
            }),
        });
        context.render_elements.push(RenderElement::TextStatic("("));
        context.render_elements.push(RenderElement::HardLine);
        Some(group_index)
    } else {
        None
    };
    let indent_index = if needs_parentheses_when_broken {
        Some(begin_indent(context.render_elements, 1))
    } else {
        None
    };

    let balanced_group_index = context.render_elements.len();
    context.render_elements.push(RenderElement::BalancedGroup {
        children: RangeRenderElement { start: 0, end: 0 },
    });
    let mut segment_index = 0;
    while segment_index < segments.len() {
        let segment = &segments[segment_index];
        let is_comment = GDScriptNodeKind::get_kind_from_ast_node(segment.expression)
            == GDScriptNodeKind::Comment;
        if is_comment && segment_index > 0 {
            context.render_elements.push(RenderElement::HardLine);
        }
        if let Some(operator) = segment.operator {
            if has_comment {
                context.render_elements.push(RenderElement::HardLine);
            } else {
                context.render_elements.push(RenderElement::BalancedLine);
            }
            if let Some(binary_node) = segment.binary_node {
                let left = binary_node
                    .child_by_field_name("left")
                    .expect("binary operator has a left operand");
                let right = binary_node
                    .child_by_field_name("right")
                    .expect("binary operator has a right operand");
                let mut child_index = 0;
                let mut has_emitted_operator = false;
                while child_index < binary_node.child_count() {
                    if let Some(child) = binary_node.child(child_index)
                        && child.start_byte() >= left.end_byte()
                        && child.end_byte() <= right.start_byte()
                        && GDScriptNodeKind::get_kind_from_ast_node(child)
                            != GDScriptNodeKind::Comment
                    {
                        if has_emitted_operator {
                            context.render_elements.push(RenderElement::Space);
                        }
                        process_node(context, child);
                        has_emitted_operator = true;
                    }
                    child_index += 1;
                }
            } else {
                process_node(context, operator);
            }
            context.render_elements.push(RenderElement::Space);
        }
        process_node(context, segment.expression);
        segment_index += 1;
    }
    let balanced_group_end = context.render_elements.len();
    if let RenderElement::BalancedGroup { children } =
        &mut context.render_elements[balanced_group_index]
    {
        *children = RangeRenderElement {
            start: balanced_group_index + 1,
            end: balanced_group_end,
        };
    }

    if let Some(indent_index) = indent_index {
        finish_indent(context.render_elements, indent_index);
    }
    if let Some(group_index) = outer_group_index {
        let branch_start = context.render_elements.len() + 1;
        context.render_elements.push(RenderElement::Branch {
            if_single_line: None,
            if_multiline: Some(RangeRenderElement {
                start: branch_start,
                end: branch_start + 2,
            }),
        });
        context.render_elements.push(RenderElement::HardLine);
        context.render_elements.push(RenderElement::TextStatic(")"));
        finish_group(context.render_elements, group_index);
    }
}

/// Returns whether an expression belongs to a delimited layout that uses one
/// structural indent when it wraps. Statement-like ancestors stop the search
/// so an outer call does not affect expressions inside a lambda body.
fn expression_is_in_single_indent_container(node: tree_sitter::Node) -> bool {
    let mut ancestor = node.parent();
    while let Some(current) = ancestor {
        let kind = GDScriptNodeKind::get_kind_from_ast_node(current);
        if matches!(
            kind,
            GDScriptNodeKind::Array
                | GDScriptNodeKind::Dictionary
                | GDScriptNodeKind::EnumeratorList
                | GDScriptNodeKind::Parameters
                | GDScriptNodeKind::Arguments
                | GDScriptNodeKind::SubscriptArguments
                | GDScriptNodeKind::ParenthesizedExpression
                | GDScriptNodeKind::MatchBody
        ) {
            return true;
        }
        if matches!(
            kind,
            GDScriptNodeKind::Assignment
                | GDScriptNodeKind::AugmentedAssignment
                | GDScriptNodeKind::ExpressionStatement
                | GDScriptNodeKind::ReturnStatement
                | GDScriptNodeKind::Lambda
                | GDScriptNodeKind::Body
        ) {
            return false;
        }
        ancestor = current.parent();
    }
    false
}

/// Formats Condition nodes (ternary if/else expressions) with a Group. Each
/// part (value, condition, alternate) goes on its own line when the expression
/// spans multiple lines.
fn process_conditional_expression(context: &mut FormatterContext, node: tree_sitter::Node) {
    let child_count = node.child_count();
    if child_count < 5 {
        process_children_with_spacing(context, node);
        return;
    }
    if !has_newline(context.input.source, node.start_byte(), node.end_byte()) {
        process_children_with_spacing(context, node);
        return;
    }

    // A multiline ternary needs parentheses to remain an expression when it
    // spans multiple lines. GDScript can parse ternaries that already use
    // parentheses or \ but not otherwise.
    let mut has_line_continuation = false;
    let mut is_inside_parenthesized_expression = false;

    let mut child_index = 0;
    while child_index < child_count {
        if let Some(child) = node.child(child_index)
            && GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::LineContinuation
        {
            has_line_continuation = true;
            break;
        }
        child_index += 1;
    }

    let mut ancestor = node.parent();
    while let Some(current_ancestor) = ancestor {
        if GDScriptNodeKind::get_kind_from_ast_node(current_ancestor)
            == GDScriptNodeKind::ParenthesizedExpression
        {
            is_inside_parenthesized_expression = true;
            break;
        }
        ancestor = current_ancestor.parent();
    }

    let needs_parentheses = !has_line_continuation && !is_inside_parenthesized_expression;
    let outer_group_index = if needs_parentheses {
        let group_index = begin_group(context.render_elements);
        context.render_elements.push(RenderElement::TextStatic("("));
        context
            .render_elements
            .push(RenderElement::ForceBreakingParent);
        context.render_elements.push(RenderElement::SoftLine);
        Some(group_index)
    } else {
        None
    };
    let outer_indent_index = if needs_parentheses {
        Some(begin_indent(context.render_elements, 1))
    } else {
        None
    };

    let group_index = begin_group(context.render_elements);
    context
        .render_elements
        .push(RenderElement::ForceBreakingParent);

    // The conditional keywords or things like not are anonymous children in the
    // syntax tree, so we have to walk every child in source order to find
    // where's what.
    let mut previous_child: Option<tree_sitter::Node> = None;
    child_index = 0;
    while child_index < child_count {
        let Some(child) = node.child(child_index) else {
            child_index += 1;
            continue;
        };
        let child_kind = GDScriptNodeKind::get_kind_from_ast_node(child);
        let is_current_conditional_keyword = child.kind() == "if" || child.kind() == "else";

        if let Some(previous) = previous_child {
            let previous_kind = GDScriptNodeKind::get_kind_from_ast_node(previous);
            if is_current_conditional_keyword
                && previous_kind != GDScriptNodeKind::LineContinuation
                && previous_kind != GDScriptNodeKind::Comment
                && !(has_line_continuation
                    && previous.end_position().row == child.start_position().row)
            {
                context.render_elements.push(RenderElement::SoftLine);
            } else {
                process_separator_between_sibling_nodes(
                    GDScriptNodeKind::Condition,
                    context.input.source,
                    &previous,
                    &child,
                    context.render_elements,
                );
            }

            if previous_kind == GDScriptNodeKind::LineContinuation {
                let indent_index = begin_indent(
                    context.render_elements,
                    context.input.continuation_indent_level,
                );
                process_node(context, child);
                finish_indent(context.render_elements, indent_index);
                previous_child = Some(child);
                child_index += 1;
                continue;
            }
        }

        if child_kind == GDScriptNodeKind::LineContinuation {
            let start_byte = child.start_byte();
            context.render_elements.push(RenderElement::Text {
                range: RangeSourceBytes {
                    start_byte,
                    end_byte: start_byte + 1,
                },
            });
            context.render_elements.push(RenderElement::HardLine);
        } else {
            process_node(context, child);
        }
        previous_child = Some(child);
        child_index += 1;
    }

    finish_group(context.render_elements, group_index);

    // If the ternary was wrapped in parentheses, it's indented, we end the
    // indent and close the parentheses.
    if let Some(indent_index) = outer_indent_index {
        finish_indent(context.render_elements, indent_index);
        context.render_elements.push(RenderElement::SoftLine);
        context.render_elements.push(RenderElement::TextStatic(")"));
        finish_group(
            context.render_elements,
            outer_group_index.expect("parenthesis group exists"),
        );
    }
}

/// Returns `true` if an attribute chain can continue across lines without needing an
/// explicit backslash because it is inside a delimited expression (inside
/// parentheses for example).
///
/// This is valid without GDScript:
///
/// ```gdscript
/// foo(value.first()
///     .second())
/// ```
///
/// But in this case GDScript cannot parse the expression without the trailing
/// backslash:
///
/// ```gdscript
/// value.first() \
///     .second()
/// ```
fn does_attribute_chain_allow_implicit_line_continuation(node: tree_sitter::Node) -> bool {
    let mut ancestor = node.parent();
    while let Some(current_ancestor) = ancestor {
        let ancestor_kind = GDScriptNodeKind::get_kind_from_ast_node(current_ancestor);
        if matches!(
            ancestor_kind,
            GDScriptNodeKind::Array
                | GDScriptNodeKind::Dictionary
                | GDScriptNodeKind::Arguments
                | GDScriptNodeKind::SubscriptArguments
                | GDScriptNodeKind::ParenthesizedExpression
        ) {
            return true;
        }
        if matches!(
            ancestor_kind,
            GDScriptNodeKind::Assignment
                | GDScriptNodeKind::AugmentedAssignment
                | GDScriptNodeKind::ExpressionStatement
                | GDScriptNodeKind::ReturnStatement
                | GDScriptNodeKind::Body
        ) {
            return false;
        }
        ancestor = current_ancestor.parent();
    }
    false
}

/// Formats Attribute nodes (dot-access chains like a.b.c()). Handles line
/// continuations and wraps long chains onto separate lines.
fn process_attribute(context: &mut FormatterContext, node: tree_sitter::Node) {
    let child_count = node.child_count();
    // An attribute node is an expression followed by dots using the dot
    // accessor and accessing members or calling methods.
    //
    // If the chain has multiple dots, we need to specifically handle
    // continuation lines. So we count the dots in the attribute chain and
    // format accordingly.
    let mut dot_count = 0;
    let mut child_index = 0;
    while child_index < child_count {
        if let Some(child) = node.child(child_index)
            && GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::TokenDot
        {
            dot_count += 1;
        }
        child_index += 1;
    }
    let has_multiple_dot_accesses = dot_count >= 2;
    if !has_multiple_dot_accesses {
        process_children_with_spacing(context, node);
        return;
    }
    let can_use_implicit_line_continuation =
        does_attribute_chain_allow_implicit_line_continuation(node);

    // GDScript does not support function call chains as a standalone statement
    // without explicit line continuations, but actually it supports chains in
    // some contexts like parenthesized expressions. We check for those two
    // cases here and adjust the formatting accordingly to make sure automatic
    // line wrapping works.
    //
    // This is valid gdscript:
    // ("test"
    //       .begins_with("t"))
    //
    // But this, without parentheses or brackets, gives an error:
    //
    // "test"
    //       .begins_with("t")
    //
    // You need a continuation line break here:
    //
    // "test" \
    //       .begins_with("t")
    let mut has_explicit_line_continuation = false;
    let mut child_index = 1;
    while child_index < child_count {
        if let Some(child) = node.child(child_index)
            && GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::LineContinuation
        {
            has_explicit_line_continuation = true;
            break;
        }
        child_index += 1;
    }

    if let Some(expr) = node.child(0) {
        process_node(context, expr);
    }

    let chain_indent_level = if can_use_implicit_line_continuation || has_explicit_line_continuation
    {
        0
    } else {
        context.input.continuation_indent_level
    };
    let mut attribute_index: u32 = 1;
    while attribute_index < child_count {
        let child = node.child(attribute_index);
        let next = node.child(attribute_index + 1);

        let is_line_continuation = if let Some(child_node) = child {
            GDScriptNodeKind::get_kind_from_ast_node(child_node)
                == GDScriptNodeKind::LineContinuation
        } else {
            false
        };
        if is_line_continuation {
            context.render_elements.push(RenderElement::Space);
            process_node(context, child.expect("line_continuation child exists"));
            attribute_index += 1;
            let dot_after_lc = node.child(attribute_index);
            let call_after_lc = node.child(attribute_index + 1);
            if let Some(dot_node) = dot_after_lc {
                let continuation_indent_index = begin_indent(
                    context.render_elements,
                    context.input.continuation_indent_level,
                );
                process_node(context, dot_node);
                if let Some(call_node) = call_after_lc {
                    if GDScriptNodeKind::get_kind_from_ast_node(call_node)
                        == GDScriptNodeKind::AttributeCall
                    {
                        process_method_call_name(context, call_node);
                        finish_indent(context.render_elements, continuation_indent_index);
                        process_method_call_arguments(
                            context,
                            call_node,
                            attribute_index + 2 >= child_count,
                        );
                    } else {
                        process_node(context, call_node);
                        finish_indent(context.render_elements, continuation_indent_index);
                    }
                } else {
                    finish_indent(context.render_elements, continuation_indent_index);
                }
            }
            attribute_index += 2;
            continue;
        }

        if !can_use_implicit_line_continuation && !has_explicit_line_continuation {
            let continuation_indent_index =
                begin_indent(context.render_elements, chain_indent_level);
            let continuation_index = context.render_elements.len() + 1;
            context.render_elements.push(RenderElement::Branch {
                if_single_line: None,
                if_multiline: Some(RangeRenderElement {
                    start: continuation_index,
                    end: continuation_index + 2,
                }),
            });
            context.render_elements.push(RenderElement::Space);
            context
                .render_elements
                .push(RenderElement::TextStatic("\\"));
            context.render_elements.push(RenderElement::SoftLine);
            if let Some(dot_node) = child {
                process_node(context, dot_node);
            }
            if let Some(call_node) = next {
                if GDScriptNodeKind::get_kind_from_ast_node(call_node)
                    == GDScriptNodeKind::AttributeCall
                {
                    process_method_call_name(context, call_node);
                    finish_indent(context.render_elements, continuation_indent_index);
                    process_method_call_arguments(
                        context,
                        call_node,
                        attribute_index + 2 >= child_count,
                    );
                } else {
                    process_node(context, call_node);
                    finish_indent(context.render_elements, continuation_indent_index);
                }
            } else {
                finish_indent(context.render_elements, continuation_indent_index);
            }
            attribute_index += 2;
            continue;
        }
        if !has_explicit_line_continuation {
            context.render_elements.push(RenderElement::SoftLine);
        }

        if let Some(dot_node) = child {
            process_node(context, dot_node);
        }
        if let Some(call_node) = next {
            if GDScriptNodeKind::get_kind_from_ast_node(call_node)
                == GDScriptNodeKind::AttributeCall
            {
                process_method_call_name(context, call_node);
                process_method_call_arguments(
                    context,
                    call_node,
                    attribute_index + 2 >= child_count,
                );
            } else {
                process_node(context, call_node);
            }
        }

        attribute_index += 2;
    }
}

fn process_method_call_name(context: &mut FormatterContext, attribute_call: tree_sitter::Node) {
    if let Some(method_name) = attribute_call.child(0) {
        process_node(context, method_name);
    }
}

/// Formats the arguments of a method call in an "attribute chain" (e.g. the
/// `arg1, arg2` in `a.b(arg1, arg2)`)
///
/// Call with `is_last_chain_call` set to `true` to tell the formatter this is
/// the final method call in the chain. The final call owns the chain's
/// outermost argument layout, while an earlier call must keep its multiline
/// arguments from forcing explicit line continuations for the rest of the
/// chain.
fn process_method_call_arguments(
    context: &mut FormatterContext,
    attribute_call: tree_sitter::Node,
    is_last_call_in_chain: bool,
) {
    let Some(args) = attribute_call.child(1) else {
        return;
    };

    if is_last_call_in_chain {
        let group_index = if does_attribute_chain_allow_implicit_line_continuation(attribute_call) {
            begin_group(context.render_elements)
        } else {
            // This chain doesn't have surrounding delimiters, so GScript will
            // need explicit backslashes to parse it if wrapped on multiple
            // lines:
            //
            // value.first() \
            //     .second()
            //
            // Here, we create groups that will stop at the first potential line
            // break so that it stops contributing to the parent group's flat
            // layout measurement. That way, if we need to wrap the code, the
            // parent group stops counting line length where the chain would
            // break into a vertical layout.
            begin_group_until_first_line_break(context.render_elements)
        };
        process_node(context, args);
        finish_group(context.render_elements, group_index);
    } else {
        let mut has_lambda_argument = false;
        let mut argument_index = 1;
        while argument_index < args.child_count() - 1 {
            if let Some(argument) = args.child(argument_index)
                && GDScriptNodeKind::get_kind_from_ast_node(argument) == GDScriptNodeKind::Lambda
            {
                has_lambda_argument = true;
                break;
            }
            argument_index += 1;
        }

        if has_lambda_argument {
            process_node(context, args);
        } else {
            // Prevent a multiline argument list from forcing the surrounding
            // method call chain to use explicit line continuations (trailing
            // "\").
            let group_index = begin_group_until_first_line_break(context.render_elements);
            process_method_arguments_flat(context, args);
            finish_group(context.render_elements, group_index);
        }
    }
}

fn process_method_arguments_flat(context: &mut FormatterContext, args: tree_sitter::Node) {
    let argument_child_count = args.child_count();
    if argument_child_count < 2 {
        return;
    }
    if let Some(open) = args.child(0) {
        process_node(context, open);
    }
    let close_parenthesis_index = argument_child_count - 1;
    let args_kind = GDScriptNodeKind::get_kind_from_ast_node(args);
    let has_trailing_comma = if close_parenthesis_index >= 2 {
        if let Some(node_before_close_paren) = args.child(close_parenthesis_index - 1) {
            GDScriptNodeKind::get_kind_from_ast_node(node_before_close_paren)
                == GDScriptNodeKind::TokenComma
        } else {
            false
        }
    } else {
        false
    };
    let body_end = if has_trailing_comma {
        close_parenthesis_index - 1
    } else {
        close_parenthesis_index
    };
    let mut previous_child: Option<tree_sitter::Node> =
        Some(args.child(0).expect("argument_child_count >= 2"));
    let mut argument_index: u32 = 1;
    while argument_index < body_end {
        if let Some(child_argument) = args.child(argument_index) {
            if let Some(ref previous_node) = previous_child {
                process_separator_between_sibling_nodes(
                    args_kind,
                    context.input.source,
                    previous_node,
                    &child_argument,
                    context.render_elements,
                );
            }
            process_node(context, child_argument);
            previous_child = Some(child_argument);
        }
        argument_index += 1;
    }
    if let Some(close) = args.child(close_parenthesis_index) {
        if let Some(ref previous_node) = previous_child {
            process_separator_between_sibling_nodes(
                args_kind,
                context.input.source,
                previous_node,
                &close,
                context.render_elements,
            );
        }
        process_node(context, close);
    }
}

/// Formats Lambda nodes with a Group for flat/break layout. Uses
/// emit_lambda_separator between lambda children. Lambda bodies always use a
/// multiline layout.
fn process_lambda(context: &mut FormatterContext, node: tree_sitter::Node) {
    let child_count = node.child_count();
    if child_count == 0 {
        return;
    }

    let group_index = begin_group(context.render_elements);

    let do_add_comma_before_trailing_comment = node.parent().is_some_and(|parent| {
        let parent_kind = GDScriptNodeKind::get_kind_from_ast_node(parent);
        matches!(
            parent_kind,
            GDScriptNodeKind::Array | GDScriptNodeKind::Arguments
        ) && parent.child_count() == 3
            && parent.child(1).is_some_and(|child| child == node)
            && !lambda_ends_with_match_node(node)
            && is_lambda_body_ending_with_comment(node)
    });

    let mut index = 0;
    let mut previous: Option<tree_sitter::Node> = None;
    while index < child_count {
        if let Some(child) = node.child(index) {
            let child_kind = GDScriptNodeKind::get_kind_from_ast_node(child);
            if let Some(ref previous_child) = previous {
                let previous_kind = GDScriptNodeKind::get_kind_from_ast_node(*previous_child);
                if child_kind == GDScriptNodeKind::Body
                    && previous_kind == GDScriptNodeKind::TokenColon
                {
                    context.render_elements.push(RenderElement::SoftLine);
                    let space_index = context.render_elements.len() + 1;
                    context.render_elements.push(RenderElement::Branch {
                        if_single_line: Some(RangeRenderElement {
                            start: space_index,
                            end: space_index + 1,
                        }),
                        if_multiline: None,
                    });
                    context.render_elements.push(RenderElement::Space);
                } else {
                    process_lambda_separator(previous_kind, child_kind, context.render_elements);
                }
            }
            if child_kind == GDScriptNodeKind::Body && do_add_comma_before_trailing_comment {
                process_body(context, child, true);
            } else {
                process_node(context, child);
            }
            previous = Some(child);
        }
        index += 1;
    }

    // Always break lambda bodies, even when the context.input wrote the body inline.
    // This also forces the surrounding collection or argument group to break.
    let mut has_body = false;
    let mut current_index: u32 = 0;
    while current_index < child_count {
        if let Some(child) = node.child(current_index) {
            if GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::Body {
                has_body = true;
                context
                    .render_elements
                    .push(RenderElement::ForceBreakingParent);
                break;
            }
        }
        current_index += 1;
    }

    let is_lambda_in_parenthesized_expression = node.parent().is_some_and(|parent_node| {
        GDScriptNodeKind::get_kind_from_ast_node(parent_node)
            == GDScriptNodeKind::ParenthesizedExpression
    });
    // With lambdas wrapped in a parenthesized expression used in an attribute
    // chain, for example, if you're calling bind on a standalone lambda, the
    // official parser cannot properly parse the closing parenthesis. It has to
    // be either tightly against the end of the lambda or on a next line at the
    // same indent level as the last lambda statement. Example:
    //
    // ```
    // var foo = (func(a):
    //     return a.length()).bind("some value")
    // ```
    let is_parenthesized_lambda_in_attribute_chain = is_lambda_in_parenthesized_expression
        && node
            .parent()
            .and_then(|parent| parent.parent())
            .is_some_and(|grandparent| {
                GDScriptNodeKind::get_kind_from_ast_node(grandparent) == GDScriptNodeKind::Attribute
            });
    if has_body
        && is_lambda_in_parenthesized_expression
        && !is_parenthesized_lambda_in_attribute_chain
    {
        context.render_elements.push(RenderElement::HardLine);
    }

    finish_group(context.render_elements, group_index);
}

fn is_lambda_body_ending_with_comment(lambda: tree_sitter::Node) -> bool {
    let mut child_index = 0;
    while child_index < lambda.child_count() {
        if let Some(child) = lambda.child(child_index)
            && GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::Body
        {
            return child
                .child(child.child_count().saturating_sub(1))
                .is_some_and(|last_child| {
                    GDScriptNodeKind::get_kind_from_ast_node(last_child)
                        == GDScriptNodeKind::Comment
                });
        }
        child_index += 1;
    }
    false
}

fn lambda_ends_with_match_node(lambda: tree_sitter::Node) -> bool {
    let mut child_index = 0;
    while child_index < lambda.child_count() {
        if let Some(child) = lambda.child(child_index)
            && GDScriptNodeKind::get_kind_from_ast_node(child) == GDScriptNodeKind::Body
        {
            let mut last_statement = None;
            let mut statement_index = 0;
            while statement_index < child.named_child_count() {
                last_statement = child.named_child(statement_index as u32);
                statement_index += 1;
            }
            return last_statement.is_some_and(|statement| {
                if GDScriptNodeKind::get_kind_from_ast_node(statement)
                    == GDScriptNodeKind::MatchBody
                {
                    return true;
                }
                let mut statement_child_index = 0;
                while statement_child_index < statement.child_count() {
                    if let Some(statement_child) = statement.child(statement_child_index)
                        && GDScriptNodeKind::get_kind_from_ast_node(statement_child)
                            == GDScriptNodeKind::MatchBody
                    {
                        return true;
                    }
                    statement_child_index += 1;
                }
                false
            });
        }
        child_index += 1;
    }
    false
}

/// Handles spacing between children of a lambda node. Deals with comments (hard
/// line), body-like nodes (hard line), specific token pairs that need no
/// separator, and defaults to a space.
fn process_lambda_separator(
    previous_kind: GDScriptNodeKind,
    current_kind: GDScriptNodeKind,
    render_elements: &mut Vec<RenderElement>,
) {
    if previous_kind == GDScriptNodeKind::Comment {
        render_elements.push(RenderElement::HardLine);
        return;
    }

    if current_kind == GDScriptNodeKind::TokenParen
        || current_kind == GDScriptNodeKind::TokenBracket
        || current_kind == GDScriptNodeKind::TokenBrace
        || current_kind == GDScriptNodeKind::TokenColon
    {
        return;
    }

    if current_kind == GDScriptNodeKind::Body
        || current_kind == GDScriptNodeKind::ClassBody
        || current_kind == GDScriptNodeKind::MatchBody
    {
        render_elements.push(RenderElement::HardLine);
        return;
    }

    if previous_kind == GDScriptNodeKind::KeywordFunc
        && current_kind == GDScriptNodeKind::Parameters
    {
        return;
    }

    if current_kind == GDScriptNodeKind::Parameters && previous_kind == GDScriptNodeKind::Identifier
    {
        return;
    }

    render_elements.push(RenderElement::Space);
}

/// Fallback formatter for any node kind without a dedicated builder. Also used
/// by other builders as a passthrough when they decide not to apply special
/// formatting. Iterates over all children and uses emit_inter_child_separator
/// to decide spacing between them. Handles line continuation tokens specially.
fn process_children_with_spacing(context: &mut FormatterContext, node: tree_sitter::Node) {
    let parent_kind = GDScriptNodeKind::get_kind_from_ast_node(node);
    let child_count = node.child_count();
    let mut index = 0;
    let mut previous: Option<tree_sitter::Node> = None;
    while index < child_count {
        if let Some(child) = node.child(index) {
            // This code is similar to the one in process_body(). See comments
            // there for some explanation of what this does and why it's needed.
            match classify_disabled_region_overlap(context, node, child, index) {
                DisabledRegionOverlapKind::CoveredFully(disabled_run) => {
                    let region = disabled_run.region;
                    if child.start_byte() == region.start {
                        if let Some(ref previous_child) = previous {
                            process_separator_between_sibling_nodes(
                                parent_kind,
                                context.input.source,
                                previous_child,
                                &child,
                                context.render_elements,
                            );
                        }
                        append_current_disabled_region_to_render_elements(context);
                    }
                    let last_covered_child = node
                        .child(disabled_run.last_covered_index)
                        .expect("last_covered_index came from this same node's children");
                    previous = Some(last_covered_child);
                    index = disabled_run.last_covered_index + 1;
                    continue;
                }
                DisabledRegionOverlapKind::PartiallyCovered => {
                    process_node(context, child);
                    previous = Some(child);
                    index += 1;
                    continue;
                }
                DisabledRegionOverlapKind::None => {}
            }

            let child_kind = GDScriptNodeKind::get_kind_from_ast_node(child);
            if let Some(ref previous_child) = previous {
                let previous_kind = GDScriptNodeKind::get_kind_from_ast_node(*previous_child);
                process_separator_between_sibling_nodes(
                    parent_kind,
                    context.input.source,
                    previous_child,
                    &child,
                    context.render_elements,
                );
                if previous_kind == GDScriptNodeKind::LineContinuation {
                    let indent_index = begin_indent(
                        context.render_elements,
                        context.input.continuation_indent_level,
                    );
                    process_node(context, child);
                    finish_indent(context.render_elements, indent_index);
                    previous = Some(child);
                    index += 1;
                    continue;
                }
            }
            if child_kind == GDScriptNodeKind::LineContinuation {
                let start = child.start_byte();
                context.render_elements.push(RenderElement::Text {
                    range: RangeSourceBytes {
                        start_byte: start,
                        end_byte: start + 1,
                    },
                });
                context.render_elements.push(RenderElement::HardLine);
                previous = Some(child);
                index += 1;
                continue;
            }
            if index == 0
                && matches!(
                    parent_kind,
                    GDScriptNodeKind::Attribute
                        | GDScriptNodeKind::Subscript
                        | GDScriptNodeKind::Call
                )
            {
                process_expression_content(context, child);
            } else {
                process_node(context, child);
            }
            previous = Some(child);
        }
        index += 1;
    }
}

/// Decides what goes between any two sibling AST nodes: a space, a newline,
/// a blank line, or nothing. Handles tokens (parens, brackets, dots, commas,
/// colons), body nodes, comments, annotations, and special parent cases like
/// InferredType and UnaryOperator.
fn process_separator_between_sibling_nodes(
    parent_kind: GDScriptNodeKind,
    source: &str,
    previous_child: &tree_sitter::Node,
    current: &tree_sitter::Node,
    render_elements: &mut Vec<RenderElement>,
) {
    let previous_kind = GDScriptNodeKind::get_kind_from_ast_node(*previous_child);
    let current_kind = GDScriptNodeKind::get_kind_from_ast_node(*current);

    if parent_kind == GDScriptNodeKind::InferredType {
        return;
    }

    if current_kind == GDScriptNodeKind::Comment {
        let previous_end_row = previous_child.end_position().row;
        let current_start_row = current.start_position().row;
        if current_start_row == previous_end_row {
            render_elements.push(RenderElement::Space);
        } else {
            render_elements.push(RenderElement::HardLine);
            if current_start_row > previous_end_row + 1 {
                render_elements.push(RenderElement::BlankLine);
            }
        }
        return;
    }

    if current_kind == GDScriptNodeKind::ElifStatement
        || current_kind == GDScriptNodeKind::ElseStatement
    {
        render_elements.push(RenderElement::HardLine);
        if current.start_position().row > previous_child.end_position().row + 1 {
            render_elements.push(RenderElement::BlankLine);
        }
        return;
    }

    if current_kind == GDScriptNodeKind::Body
        || current_kind == GDScriptNodeKind::ClassBody
        || current_kind == GDScriptNodeKind::MatchBody
        || current_kind == GDScriptNodeKind::SetBody
        || current_kind == GDScriptNodeKind::GetBody
    {
        render_elements.push(RenderElement::HardLine);
        return;
    }

    if current_kind == GDScriptNodeKind::SetGet {
        return;
    }

    if previous_kind == GDScriptNodeKind::TokenParen
        || previous_kind == GDScriptNodeKind::TokenBracket
        || previous_kind == GDScriptNodeKind::TokenBrace
    {
        return;
    }

    if previous_kind == GDScriptNodeKind::Comment {
        render_elements.push(RenderElement::HardLine);
        return;
    }

    if current_kind == GDScriptNodeKind::TokenParen
        || current_kind == GDScriptNodeKind::TokenBracket
        || current_kind == GDScriptNodeKind::TokenBrace
        || current_kind == GDScriptNodeKind::SubscriptArguments
    {
        return;
    }

    if previous_kind == GDScriptNodeKind::TokenDot || current_kind == GDScriptNodeKind::TokenDot {
        return;
    }

    if current_kind == GDScriptNodeKind::TokenComma {
        return;
    }

    if current_kind == GDScriptNodeKind::TokenColon {
        return;
    }

    if (previous_kind == GDScriptNodeKind::Identifier
        || previous_kind == GDScriptNodeKind::NameInit
        || previous_kind == GDScriptNodeKind::NameSet
        || previous_kind == GDScriptNodeKind::NameGet)
        && (current_kind == GDScriptNodeKind::Parameters
            || current_kind == GDScriptNodeKind::Arguments)
    {
        return;
    }

    if previous_kind == GDScriptNodeKind::LineContinuation {
        return;
    }

    if previous_child.kind() == "..." {
        return;
    }

    if parent_kind == GDScriptNodeKind::UnaryOperator
        && (previous_child.kind() == "~"
            || previous_child.kind() == "!"
            || previous_kind == GDScriptNodeKind::Operator)
    {
        return;
    }

    if parent_kind == GDScriptNodeKind::Lambda
        && previous_kind == GDScriptNodeKind::KeywordFunc
        && current_kind == GDScriptNodeKind::Parameters
    {
        return;
    }

    if previous_child.kind() == "@" {
        return;
    }

    // Variable annotations (@export, @onready) stay inline even when they have
    // arguments. Other annotations, like @warning_ignore, go on their own line
    // above the variable.
    if previous_kind == GDScriptNodeKind::Annotations
        && matches!(
            parent_kind,
            GDScriptNodeKind::Variable
                | GDScriptNodeKind::ExportVariable
                | GDScriptNodeKind::OnReadyVariable
        )
    {
        let mut annotations_can_inline = true;
        let mut annotation_index = 0;
        while annotation_index < previous_child.child_count() {
            if let Some(annotation) = previous_child.child(annotation_index)
                && !is_annotation_that_should_stay_inline(source, annotation)
            {
                annotations_can_inline = false;
                break;
            }
            annotation_index += 1;
        }
        if annotations_can_inline {
            render_elements.push(RenderElement::Space);
        } else {
            render_elements.push(RenderElement::HardLine);
        }
        return;
    }

    // If the previous child is an annotations node and any of the annotations
    // has arguments (e.g. @rpc("any_peer")), keep the annotation on its own line.
    if previous_kind == GDScriptNodeKind::Annotations {
        let annotation_count = previous_child.child_count();
        let mut annotation_index = 0;
        while annotation_index < annotation_count {
            if let Some(annotation) = previous_child.child(annotation_index) {
                if annotation.child_count() > 2 {
                    render_elements.push(RenderElement::HardLine);
                    return;
                }
            }
            annotation_index += 1;
        }
    }

    render_elements.push(RenderElement::Space);
}

/// Formats the source node (topmost tree-sitter AST node) when the reorder_code
/// option is enabled. Calls the code sorting module to sort top-level
/// declarations into groups (signals, enums, constants, variables, methods,
/// classes).
fn process_source_reorder(context: &mut FormatterContext, node: tree_sitter::Node) {
    let source = context.input.source;
    let plan = reorder::build_reorder_plan(node, source);
    if plan.items.is_empty() {
        // Without a declaration, standalone annotations have nothing to attach
        // to.
        process_children_with_spacing(context, node);
        return;
    }
    let mut previous_declaration_kind: Option<DeclarationKind> = None;
    let mut previous_is_double_spaced = false;
    let mut previous_child_index: Option<u32> = None;
    let mut previous_was_region_start = false;
    let mut is_first = true;

    let mut item_index = 0;
    while item_index < plan.items.len() {
        let item = &plan.items[item_index];
        let child_kind = node
            .child(item.child_index)
            .map(GDScriptNodeKind::get_kind_from_ast_node);
        let is_region_start = child_kind == Some(GDScriptNodeKind::RegionStart);
        let is_region_end = child_kind == Some(GDScriptNodeKind::RegionEnd);

        // If we are at the beginning of a region, we need to look at the next
        // declaration to know how much spacing to use. E.g. if a region
        // starts with a function, we need to add two lines
        let mut declaration_kind_used_for_spacing = item.declaration_kind;
        if is_region_start {
            let mut next_item_index = item_index + 1;
            while next_item_index < plan.items.len() {
                let next_item = &plan.items[next_item_index];
                if next_item.declaration_kind != DeclarationKind::RegionStartOrEnd {
                    declaration_kind_used_for_spacing = next_item.declaration_kind;
                    break;
                }
                next_item_index += 1;
            }
        }
        let current_needs_two_blank = matches!(
            declaration_kind_used_for_spacing,
            DeclarationKind::Method | DeclarationKind::InnerClass
        );
        let is_in_source_order = match previous_child_index {
            Some(index) => index < item.child_index,
            None => false,
        };
        if !is_first && (is_region_end || previous_was_region_start) {
            context.render_elements.push(RenderElement::HardLine);
        } else if !is_first {
            if let Some(ref previous_child) = previous_declaration_kind {
                if previous_child == &declaration_kind_used_for_spacing
                    && !previous_is_double_spaced
                    && !current_needs_two_blank
                {
                    context.render_elements.push(RenderElement::HardLine);
                    if item.has_blank_line_before && is_in_source_order {
                        context.render_elements.push(RenderElement::BlankLine);
                    }
                } else if previous_is_double_spaced || current_needs_two_blank {
                    let count = if current_needs_two_blank {
                        context.input.blank_lines_around_definitions
                    } else {
                        2
                    };
                    push_blank_lines(context.render_elements, count);
                } else if matches!(
                    previous_child,
                    DeclarationKind::ClassAnnotation
                        | DeclarationKind::ClassName
                        | DeclarationKind::Extends
                        | DeclarationKind::ClassDocstring
                ) && matches!(
                    declaration_kind_used_for_spacing,
                    DeclarationKind::ClassAnnotation
                        | DeclarationKind::ClassName
                        | DeclarationKind::Extends
                        | DeclarationKind::ClassDocstring
                ) {
                    context.render_elements.push(RenderElement::HardLine);
                } else {
                    context.render_elements.push(RenderElement::HardLine);
                    context.render_elements.push(RenderElement::BlankLine);
                }
            }
        }
        is_first = false;
        if item.declaration_kind != DeclarationKind::RegionStartOrEnd
            || previous_declaration_kind.is_none()
        {
            previous_declaration_kind = Some(item.declaration_kind);
            previous_is_double_spaced = current_needs_two_blank;
        }
        previous_was_region_start = is_region_start;
        previous_child_index = Some(item.child_index);

        // Output source children attached before the declaration.
        if item.declaration_kind != DeclarationKind::ClassDocstring {
            let declaration_start_byte = match node.child(item.child_index) {
                Some(child) => child.start_byte(),
                None => 0,
            };
            let mut attached_before_declaration_index = 0;
            while attached_before_declaration_index
                < item.child_indices_attached_before_declaration.len()
            {
                let child_index_attached_before_declaration = item
                    .child_indices_attached_before_declaration[attached_before_declaration_index];
                if let Some(child) = node.child(child_index_attached_before_declaration) {
                    process_node(context, child);
                    let next_child_start_byte = if attached_before_declaration_index + 1
                        < item.child_indices_attached_before_declaration.len()
                    {
                        let next_child_index_attached_before_declaration = item
                            .child_indices_attached_before_declaration
                            [attached_before_declaration_index + 1];
                        match node.child(next_child_index_attached_before_declaration) {
                            Some(next_child) => next_child.start_byte(),
                            None => declaration_start_byte,
                        }
                    } else {
                        declaration_start_byte
                    };
                    if has_newline(source, child.end_byte(), next_child_start_byte) {
                        context.render_elements.push(RenderElement::HardLine);
                    } else {
                        context.render_elements.push(RenderElement::Space);
                    }
                }
                attached_before_declaration_index += 1;
            }
        }

        if item.declaration_kind == DeclarationKind::ClassDocstring {
            let mut docstring_index = 0;
            while docstring_index < item.child_indices_attached_before_declaration.len() {
                let docstring_child_index =
                    item.child_indices_attached_before_declaration[docstring_index];
                if let Some(child) = node.child(docstring_child_index) {
                    process_node(context, child);
                    context.render_elements.push(RenderElement::HardLine);
                }
                docstring_index += 1;
            }
        } else if let Some(child) = node.child(item.child_index) {
            if let Some(sub_child_index) = item.sub_child {
                if let Some(sub) = child.child(sub_child_index) {
                    process_node(context, sub);
                }
            } else if item.split_extends {
                // When splitting extends, we build the class_name_statement children
                // one by one, skipping the extends child (it's emitted as a separate
                // reorder item).
                let parent_kind = GDScriptNodeKind::get_kind_from_ast_node(child);
                let class_name_child_count = child.child_count();
                let mut previous_node: Option<tree_sitter::Node> = None;
                let mut child_index: u32 = 0;
                while child_index < class_name_child_count {
                    let Some(sub) = child.child(child_index) else {
                        child_index += 1;
                        continue;
                    };
                    let sub_child_kind = GDScriptNodeKind::get_kind_from_ast_node(sub);
                    if sub_child_kind == GDScriptNodeKind::Extends {
                        child_index += 1;
                        continue;
                    }
                    if let Some(ref previous_node) = previous_node {
                        process_separator_between_sibling_nodes(
                            parent_kind,
                            context.input.source,
                            previous_node,
                            &sub,
                            context.render_elements,
                        );
                    }
                    process_node(context, sub);
                    previous_node = Some(sub);
                    child_index += 1;
                }
            } else {
                process_node(context, child);
            }
        }

        let declaration_end_byte: usize = match node.child(item.child_index) {
            Some(child) => child.end_byte(),
            None => 0,
        };
        let mut attached_after_declaration_index = 0;
        while attached_after_declaration_index < item.child_indices_attached_after_declaration.len()
        {
            let child_index_attached_after_declaration =
                item.child_indices_attached_after_declaration[attached_after_declaration_index];
            if let Some(child) = node.child(child_index_attached_after_declaration) {
                if has_newline(source, declaration_end_byte, child.start_byte()) {
                    context.render_elements.push(RenderElement::HardLine);
                } else {
                    context.render_elements.push(RenderElement::Space);
                }
                process_node(context, child);
            }
            attached_after_declaration_index += 1;
        }
        item_index += 1;
    }
}

/// Entry point for formatting a code file. Takes the root parsed GDScript AST
/// node and starts walking through the AST. This function directly populates
/// the `render_elements` argument passed in with tokens that form an intermediate
/// representation of the code that the renderer uses to build the final output.
///
/// We use a Wadler-style pretty printing algorithm to build the formatted
/// output in the renderer module. This formatter module places potential line
/// breaks in the `render_elements` vector, and the renderer then decides where
/// to apply line breaks depending on the desired (and configurable) maximum
/// line length.
pub fn build_formatter_intermediate_representation(
    input: &ParseInput,
    render_elements: &mut Vec<RenderElement>,
) {
    render_elements.clear();
    let root = input.tree.root_node();
    render_elements.reserve(root.named_child_count() * 8);
    let mut context = FormatterContext {
        input,
        render_elements,
        disabled_region_index: 0,
        disabled_region_was_emitted: false,
    };
    process_source(&mut context, root);
}
